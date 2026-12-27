// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! SQLite resource-lock adapter (spec section 9).

use async_trait::async_trait;
use sqlx::SqlitePool;

use crate::adapters::storage::sqlite::{begin_immediate, busy_as_conflict};
use crate::contracts::errors::{LockError, StorageError};
use crate::contracts::models::{AttemptId, TaskId, TaskStatus};
use crate::contracts::ports::{
    ResourceLease, ResourceLeaseRequest, ResourceLeaseStatus, ResourceLockRepository,
};

/// Acquires, renews and releases durable resource locks.
#[derive(Debug, Clone)]
pub struct SqliteResourceLockRepository {
    pool: SqlitePool,
}

impl SqliteResourceLockRepository {
    /// Creates an adapter over the supplied pool.
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

fn normalize(keys: &[String]) -> Result<Vec<String>, LockError> {
    if keys.iter().any(|key| key.trim() != key || key.is_empty()) {
        return Err(LockError::NotOwner {
            task_id: String::new(),
            key: "resource keys must be non-empty and already trimmed".to_string(),
        });
    }
    let mut sorted = keys.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    if sorted.len() != keys.len() {
        return Err(LockError::NotOwner {
            task_id: String::new(),
            key: "duplicate resource keys".to_string(),
        });
    }
    Ok(sorted)
}

// An invalid interval must never evict a holder or shorten a lease through
// integer wraparound. The current time is independent of the caller's TTL.
fn lease_times(request: &ResourceLeaseRequest) -> Result<(i64, i64), LockError> {
    let now = i64::try_from(request.now_millis).map_err(|_| LockError::InvalidLeaseTime)?;
    let expires =
        i64::try_from(request.expires_at_millis).map_err(|_| LockError::InvalidLeaseTime)?;
    if expires <= now {
        return Err(LockError::InvalidLeaseTime);
    }
    Ok((now, expires))
}

fn storage_to_lock(error: StorageError, key: String) -> LockError {
    match error {
        StorageError::Conflict { .. } => LockError::Conflict {
            key,
            owner: "another writer".to_string(),
        },
        other => panic!("unexpected storage failure: {other}"),
    }
}

fn map_row(error: sqlx::Error) -> StorageError {
    match error {
        sqlx::Error::RowNotFound => StorageError::NotFound {
            entity: "resource lease".to_string(),
            id: String::new(),
        },
        _ => crate::adapters::storage::sqlite::busy_as_conflict(error),
    }
}

#[async_trait]
impl ResourceLockRepository for SqliteResourceLockRepository {
    async fn acquire_all(
        &self,
        request: ResourceLeaseRequest,
    ) -> Result<Vec<ResourceLease>, LockError> {
        let keys = normalize(&request.keys)?;
        let error_key = keys
            .first()
            .cloned()
            .unwrap_or_else(|| "all locks".to_string());
        let task_id = request.task_id.as_str();
        let attempt_id = request.attempt_id.as_str();
        let (now, expires) = lease_times(&request)?;
        let mut tx = begin_immediate(&self.pool)
            .await
            .map_err(|error| storage_to_lock(error, error_key.clone()))?;

        let active_attempt = sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM attempts \
             WHERE id = ? AND task_id = ? AND ended_at IS NULL)",
        )
        .bind(attempt_id)
        .bind(task_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| busy_as_conflict(error).into_lock(error_key.clone()))?;
        if active_attempt != 1 {
            tx.rollback()
                .await
                .map_err(|error| busy_as_conflict(error).into_lock(error_key.clone()))?;
            return Err(LockError::AttemptNotActive {
                task_id: task_id.to_string(),
                attempt_id: attempt_id.to_string(),
            });
        }
        if keys.is_empty() {
            tx.commit()
                .await
                .map_err(|error| busy_as_conflict(error).into_lock(error_key))?;
            return Ok(Vec::new());
        }
        let keys_json = serde_json::to_string(&keys).expect("serialize resource keys");

        sqlx::query("DELETE FROM resource_locks WHERE expires_at <= ?")
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|error| busy_as_conflict(error).into_lock(keys[0].clone()))?;

        let conflicting = sqlx::query_as::<_, (String, String)>(
            "SELECT key, owner_task_id FROM resource_locks \
             WHERE expires_at > ? AND (owner_task_id <> ? OR owner_attempt_id <> ?) \
             AND key IN (SELECT value FROM json_each(?)) ORDER BY key LIMIT 1",
        )
        .bind(now)
        .bind(task_id)
        .bind(attempt_id)
        .bind(&keys_json)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| busy_as_conflict(error).into_lock(keys[0].clone()))?;

        if let Some((key, owner)) = conflicting {
            tx.rollback()
                .await
                .map_err(|error| busy_as_conflict(error).into_lock(key.clone()))?;
            return Err(LockError::Conflict { key, owner });
        }

        let first_key = keys[0].clone();
        for key in &keys {
            sqlx::query(
                "INSERT INTO resource_locks (key, owner_task_id, owner_attempt_id, expires_at) \
                 VALUES (?, ?, ?, ?) \
                 ON CONFLICT(key) DO UPDATE SET expires_at = excluded.expires_at \
                 WHERE resource_locks.owner_task_id = excluded.owner_task_id \
                   AND resource_locks.owner_attempt_id = excluded.owner_attempt_id",
            )
            .bind(key)
            .bind(task_id)
            .bind(attempt_id)
            .bind(expires)
            .execute(&mut *tx)
            .await
            .map_err(|error| busy_as_conflict(error).into_lock(key.clone()))?
            .rows_affected();
        }

        tx.commit()
            .await
            .map_err(|error| busy_as_conflict(error).into_lock(first_key.clone()))?;
        Ok(keys
            .into_iter()
            .map(|key| ResourceLease {
                key,
                expires_at_millis: request.expires_at_millis,
            })
            .collect())
    }

    async fn renew_all(
        &self,
        request: ResourceLeaseRequest,
    ) -> Result<Vec<ResourceLease>, LockError> {
        let keys = normalize(&request.keys)?;
        if keys.is_empty() {
            return Err(LockError::NotOwner {
                task_id: request.task_id.to_string(),
                key: "all locks".to_string(),
            });
        }
        let keys_json = serde_json::to_string(&keys).expect("serialize resource keys");
        let (now, expires) = lease_times(&request)?;
        let task_id = request.task_id;
        let attempt_id = request.attempt_id;
        let mut tx = begin_immediate(&self.pool)
            .await
            .map_err(|error| storage_to_lock(error, task_id.to_string()))?;
        let active_attempt = sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM attempts \
             WHERE id = ? AND task_id = ? AND ended_at IS NULL)",
        )
        .bind(attempt_id.as_str())
        .bind(task_id.as_str())
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| busy_as_conflict(error).into_lock(task_id.to_string()))?;
        if active_attempt != 1 {
            tx.rollback()
                .await
                .map_err(|error| busy_as_conflict(error).into_lock(task_id.to_string()))?;
            return Err(LockError::AttemptNotActive {
                task_id: task_id.to_string(),
                attempt_id: attempt_id.to_string(),
            });
        }
        let conflicting = sqlx::query_scalar::<_, String>(
            "SELECT key FROM resource_locks \
             WHERE expires_at > ? AND (owner_task_id <> ? OR owner_attempt_id <> ?) \
             AND key IN (SELECT value FROM json_each(?)) ORDER BY key LIMIT 1",
        )
        .bind(now)
        .bind(task_id.as_str())
        .bind(attempt_id.as_str())
        .bind(&keys_json)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| busy_as_conflict(error).into_lock(task_id.to_string()))?;
        if let Some(key) = conflicting {
            tx.rollback()
                .await
                .map_err(|error| busy_as_conflict(error).into_lock(key.clone()))?;
            return Err(LockError::NotOwner {
                task_id: task_id.to_string(),
                key,
            });
        }
        let rows = sqlx::query_as::<_, (String, i64)>(
            "SELECT key, expires_at FROM resource_locks \
             WHERE owner_task_id = ? AND owner_attempt_id = ? \
             AND key IN (SELECT value FROM json_each(?)) ORDER BY key",
        )
        .bind(task_id.as_str())
        .bind(attempt_id.as_str())
        .bind(&keys_json)
        .fetch_all(&mut *tx)
        .await
        .map_err(|error| busy_as_conflict(error).into_lock(task_id.to_string()))?;
        if rows.len() != keys.len() {
            let key = keys
                .iter()
                .find(|key| !rows.iter().any(|(owned, _)| owned == *key))
                .cloned()
                .unwrap_or_else(|| "all locks".to_string());
            tx.rollback()
                .await
                .map_err(|error| busy_as_conflict(error).into_lock(key.clone()))?;
            return Err(LockError::NotOwner {
                task_id: task_id.to_string(),
                key,
            });
        }
        if let Some((key, _)) = rows.iter().find(|(_, expires_at)| *expires_at <= now) {
            let key = key.clone();
            tx.rollback()
                .await
                .map_err(|error| busy_as_conflict(error).into_lock(key.clone()))?;
            return Err(LockError::LeaseExpired {
                task_id: task_id.to_string(),
                key,
            });
        }
        let renewed = sqlx::query(
            "UPDATE resource_locks SET expires_at = ? \
             WHERE owner_task_id = ? AND owner_attempt_id = ? AND expires_at > ? \
             AND key IN (SELECT value FROM json_each(?))",
        )
        .bind(expires)
        .bind(task_id.as_str())
        .bind(attempt_id.as_str())
        .bind(now)
        .bind(&keys_json)
        .execute(&mut *tx)
        .await
        .map_err(|error| busy_as_conflict(error).into_lock(task_id.to_string()))?
        .rows_affected() as usize;
        if renewed != keys.len() {
            tx.rollback()
                .await
                .map_err(|error| busy_as_conflict(error).into_lock(task_id.to_string()))?;
            return Err(LockError::NotOwner {
                task_id: task_id.to_string(),
                key: "all locks".to_string(),
            });
        }
        tx.commit()
            .await
            .map_err(|error| busy_as_conflict(error).into_lock(task_id.to_string()))?;
        Ok(keys
            .into_iter()
            .map(|key| ResourceLease {
                key,
                expires_at_millis: request.expires_at_millis,
            })
            .collect())
    }

    async fn release_all(
        &self,
        task_id: &TaskId,
        attempt_id: &AttemptId,
    ) -> Result<usize, LockError> {
        let mut tx = begin_immediate(&self.pool)
            .await
            .map_err(|error| storage_to_lock(error, task_id.to_string()))?;
        let released = sqlx::query(
            "DELETE FROM resource_locks WHERE owner_task_id = ? AND owner_attempt_id = ?",
        )
        .bind(task_id.as_str())
        .bind(attempt_id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(|error| busy_as_conflict(error).into_lock(task_id.to_string()))?
        .rows_affected() as usize;
        tx.commit()
            .await
            .map_err(|error| busy_as_conflict(error).into_lock(task_id.to_string()))?;
        Ok(released)
    }

    async fn release_all_if_status(
        &self,
        task_id: &TaskId,
        attempt_id: &AttemptId,
        statuses: &[TaskStatus],
    ) -> Result<usize, LockError> {
        let mut tx = begin_immediate(&self.pool)
            .await
            .map_err(|error| storage_to_lock(error, task_id.to_string()))?;
        let stored = sqlx::query_scalar::<_, String>("SELECT status FROM tasks WHERE id = ?")
            .bind(task_id.as_str())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| busy_as_conflict(error).into_lock(task_id.to_string()))?;
        let Some(stored) = stored else {
            tx.rollback()
                .await
                .map_err(|error| busy_as_conflict(error).into_lock(task_id.to_string()))?;
            return Ok(0);
        };
        // The status read and the delete share one BEGIN IMMEDIATE transaction: a requeue
        // that committed before this point is seen and keeps its leases; one that commits
        // later finds the leases already gone and acquires afresh.
        if !TaskStatus::parse(&stored).is_some_and(|status| statuses.contains(&status)) {
            tx.rollback()
                .await
                .map_err(|error| busy_as_conflict(error).into_lock(task_id.to_string()))?;
            return Ok(0);
        }
        let released = sqlx::query(
            "DELETE FROM resource_locks WHERE owner_task_id = ? AND owner_attempt_id = ?",
        )
        .bind(task_id.as_str())
        .bind(attempt_id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(|error| busy_as_conflict(error).into_lock(task_id.to_string()))?
        .rows_affected() as usize;
        tx.commit()
            .await
            .map_err(|error| busy_as_conflict(error).into_lock(task_id.to_string()))?;
        Ok(released)
    }

    async fn active_leases(&self) -> Result<Vec<ResourceLeaseStatus>, StorageError> {
        let rows = sqlx::query_as::<_, (String, String, String, i64)>(
            "SELECT key, owner_task_id, owner_attempt_id, expires_at FROM resource_locks \
             ORDER BY key, owner_task_id, owner_attempt_id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_row)?;
        Ok(rows
            .into_iter()
            .map(
                |(key, owner_task_id, owner_attempt_id, expires_at)| ResourceLeaseStatus {
                    key,
                    owner_task_id,
                    owner_attempt_id,
                    expires_at_millis: expires_at.max(0) as u64,
                },
            )
            .collect())
    }
}

trait IntoLock {
    fn into_lock(self, key: String) -> LockError;
}

impl IntoLock for StorageError {
    fn into_lock(self, key: String) -> LockError {
        storage_to_lock(self, key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::migrate;
    use tempfile::TempDir;

    async fn repository() -> (SqliteResourceLockRepository, TempDir) {
        let temp = TempDir::new().expect("temporary directory");
        let pool = crate::adapters::storage::sqlite::open(&temp.path().join("octog.db"))
            .await
            .expect("open SQLite");
        migrate!("./migrations")
            .run(&pool)
            .await
            .expect("run migrations");
        (SqliteResourceLockRepository::new(pool), temp)
    }

    fn request(task: &str, keys: &[&str], expires_at: u64) -> ResourceLeaseRequest {
        request_for(
            task,
            "attempt",
            keys,
            expires_at.saturating_sub(120_000),
            expires_at,
        )
    }

    fn request_for(
        task: &str,
        attempt: &str,
        keys: &[&str],
        now_millis: u64,
        expires_at_millis: u64,
    ) -> ResourceLeaseRequest {
        ResourceLeaseRequest {
            task_id: TaskId::new(task),
            attempt_id: AttemptId::new(attempt),
            keys: keys.iter().map(|key| (*key).to_string()).collect(),
            now_millis,
            expires_at_millis,
        }
    }

    async fn expiry(repository: &SqliteResourceLockRepository, key: &str) -> i64 {
        sqlx::query_scalar("SELECT expires_at FROM resource_locks WHERE key = ?")
            .bind(key)
            .fetch_one(&repository.pool)
            .await
            .expect("lease expiry")
    }

    async fn seed_attempt(
        repository: &SqliteResourceLockRepository,
        task: &str,
        attempt: &str,
        ended_at: Option<i64>,
    ) {
        sqlx::query("INSERT OR IGNORE INTO sessions (id, created_at) VALUES ('session', 1)")
            .execute(&repository.pool)
            .await
            .expect("seed session");
        sqlx::query(
            "INSERT OR IGNORE INTO tasks (id, status, updated_at) VALUES (?, 'running', 1)",
        )
        .bind(task)
        .execute(&repository.pool)
        .await
        .expect("seed task");
        sqlx::query(
            "INSERT INTO attempts (id, task_id, session_id, reason, started_at, ended_at) \
             VALUES (?, ?, 'session', 'initial', 1, ?)",
        )
        .bind(attempt)
        .bind(task)
        .bind(ended_at)
        .execute(&repository.pool)
        .await
        .expect("seed attempt");
    }

    #[tokio::test]
    async fn ended_attempt_cannot_reacquire_after_expiry() {
        let (repository, _temp) = repository().await;
        seed_attempt(&repository, "task", "attempt-a", Some(50)).await;
        sqlx::query(
            "INSERT INTO resource_locks \
             (key, owner_task_id, owner_attempt_id, expires_at) \
             VALUES ('resource', 'task', 'attempt-a', 100)",
        )
        .execute(&repository.pool)
        .await
        .expect("seed expired lease");

        let result = repository
            .acquire_all(request_for("task", "attempt-a", &["resource"], 200, 300))
            .await;

        assert!(
            matches!(
                result,
                Err(LockError::AttemptNotActive {
                    ref task_id,
                    ref attempt_id
                }) if task_id == "task" && attempt_id == "attempt-a"
            ),
            "an ended Attempt must not acquire locks, got {result:?}"
        );
        assert_eq!(
            expiry(&repository, "resource").await,
            100,
            "a rejected Attempt must not clean up or replace leases"
        );
    }

    #[tokio::test]
    async fn ended_attempt_cannot_acquire_empty_keys() {
        let (repository, _temp) = repository().await;
        seed_attempt(&repository, "task", "attempt-a", Some(50)).await;

        let result = repository
            .acquire_all(request_for("task", "attempt-a", &[], 200, 300))
            .await;

        assert!(
            matches!(result, Err(LockError::AttemptNotActive { .. })),
            "an ended Attempt must not acquire an empty key set, got {result:?}"
        );
    }

    #[tokio::test]
    async fn cross_task_attempt_cannot_acquire_empty_keys() {
        let (repository, _temp) = repository().await;
        seed_attempt(&repository, "task-a", "attempt-a", None).await;

        let result = repository
            .acquire_all(request_for("task-b", "attempt-a", &[], 0, 300))
            .await;

        assert!(
            matches!(result, Err(LockError::AttemptNotActive { .. })),
            "a cross-Task Attempt must not acquire an empty key set, got {result:?}"
        );
    }

    #[tokio::test]
    async fn nonexistent_attempt_cannot_acquire_empty_keys() {
        let (repository, _temp) = repository().await;
        seed_attempt(&repository, "task", "other-attempt", None).await;

        let result = repository
            .acquire_all(request_for("task", "attempt", &[], 0, 300))
            .await;

        assert!(
            matches!(result, Err(LockError::AttemptNotActive { .. })),
            "a nonexistent Attempt must not acquire an empty key set, got {result:?}"
        );
    }

    #[tokio::test]
    async fn ended_attempt_cannot_renew_an_active_lease() {
        let (repository, _temp) = repository().await;
        seed_attempt(&repository, "task", "attempt-a", Some(50)).await;
        sqlx::query(
            "INSERT INTO resource_locks \
             (key, owner_task_id, owner_attempt_id, expires_at) \
             VALUES ('resource', 'task', 'attempt-a', 500)",
        )
        .execute(&repository.pool)
        .await
        .expect("seed active lease");

        let result = repository
            .renew_all(request_for("task", "attempt-a", &["resource"], 100, 600))
            .await;

        assert!(
            matches!(result, Err(LockError::AttemptNotActive { .. })),
            "an ended Attempt must not renew locks, got {result:?}"
        );
        assert_eq!(expiry(&repository, "resource").await, 500);
    }

    #[tokio::test]
    async fn cross_task_attempt_cannot_acquire() {
        let (repository, _temp) = repository().await;
        seed_attempt(&repository, "task-a", "attempt-a", None).await;

        let result = repository
            .acquire_all(request_for("task-b", "attempt-a", &["resource"], 0, 300))
            .await;

        assert!(
            matches!(result, Err(LockError::AttemptNotActive { .. })),
            "an Attempt owned by another Task must not acquire locks, got {result:?}"
        );
    }

    #[tokio::test]
    async fn nonexistent_attempt_cannot_acquire() {
        let (repository, _temp) = repository().await;
        seed_attempt(&repository, "task", "other-attempt", None).await;

        let result = repository
            .acquire_all(request("task", &["resource"], 300))
            .await;

        assert!(
            matches!(result, Err(LockError::AttemptNotActive { .. })),
            "a nonexistent Attempt must not acquire locks, got {result:?}"
        );
    }

    #[tokio::test]
    async fn acquires_sorted_keys_atomically_and_is_idempotent() {
        let (repository, _temp) = repository().await;
        seed_attempt(&repository, "task", "attempt", None).await;
        let leases = repository
            .acquire_all(request("task", &["b", "a"], 1_000))
            .await
            .expect("acquire locks");
        let keys = leases
            .iter()
            .map(|lease| lease.key.as_str())
            .collect::<Vec<_>>();
        assert_eq!(keys, ["a", "b"]);
        let leases = repository
            .acquire_all(request("task", &["a"], 2_000))
            .await
            .expect("reacquire own locks");
        assert_eq!(leases[0].expires_at_millis, 2_000);
    }

    #[tokio::test]
    async fn rejects_conflicting_and_invalid_requests() {
        let (repository, _temp) = repository().await;
        seed_attempt(&repository, "owner", "attempt-owner", None).await;
        seed_attempt(&repository, "other", "attempt-other", None).await;
        repository
            .acquire_all(request_for("owner", "attempt-owner", &["a"], 0, 1_000))
            .await
            .expect("acquire lock");
        assert!(matches!(
            repository
                .acquire_all(request_for("other", "attempt-other", &["a"], 0, 1_001))
                .await,
            Err(LockError::Conflict { ref owner, .. }) if owner == "owner"
        ));
        assert!(
            repository
                .acquire_all(request("task", &["x", "x"], 1))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn renews_and_releases_only_owned_locks() {
        let (repository, _temp) = repository().await;
        seed_attempt(&repository, "task", "attempt", None).await;
        repository
            .acquire_all(request("task", &["a", "b"], 1_000))
            .await
            .expect("acquire locks");
        assert_eq!(
            repository
                .release_all(&TaskId::new("other"), &AttemptId::new("attempt"))
                .await
                .expect("release"),
            0
        );
        assert_eq!(
            repository
                .release_all(&TaskId::new("task"), &AttemptId::new("attempt"))
                .await
                .expect("release"),
            2
        );
        assert!(
            repository
                .renew_all(request("task", &["a"], 2_000))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn an_expired_lease_cannot_be_renewed() {
        let (repository, _temp) = repository().await;
        seed_attempt(&repository, "task", "attempt", None).await;
        repository
            .acquire_all(request("task", &["a"], 1))
            .await
            .expect("acquire lock");
        assert!(matches!(
            repository
                .renew_all(request_for("task", "attempt", &["a"], 1, 121_000))
                .await,
            Err(LockError::LeaseExpired { ref key, .. }) if key == "a"
        ));
    }

    #[tokio::test]
    async fn a_stale_attempt_cannot_renew_or_release_its_replacements_lock() {
        let (repository, _temp) = repository().await;
        seed_attempt(&repository, "task", "attempt-a", None).await;
        seed_attempt(&repository, "task", "attempt-b", None).await;
        repository
            .acquire_all(request_for("task", "attempt-a", &["resource"], 0, 100))
            .await
            .expect("first attempt");
        repository
            .acquire_all(request_for("task", "attempt-b", &["resource"], 100, 200))
            .await
            .expect("second attempt takes over");
        assert!(matches!(
            repository
                .renew_all(request_for("task", "attempt-a", &["resource"], 100, 300))
                .await,
            Err(LockError::NotOwner { ref key, .. }) if key == "resource"
        ));
        assert_eq!(expiry(&repository, "resource").await, 200);
        assert_eq!(
            repository
                .release_all_if_status(
                    &TaskId::new("task"),
                    &AttemptId::new("attempt-a"),
                    &[TaskStatus::Running],
                )
                .await
                .expect("stale fenced release"),
            0
        );
        assert_eq!(expiry(&repository, "resource").await, 200);
        assert_eq!(
            repository
                .release_all(&TaskId::new("task"), &AttemptId::new("attempt-a"))
                .await
                .expect("stale release"),
            0
        );
        assert_eq!(expiry(&repository, "resource").await, 200);
    }

    #[tokio::test]
    async fn renewal_rejects_partial_loss_without_changing_surviving_leases() {
        let (repository, _temp) = repository().await;
        seed_attempt(&repository, "task", "attempt-a", None).await;
        seed_attempt(&repository, "task", "attempt-b", None).await;
        repository
            .acquire_all(request_for("task", "attempt-a", &["r1"], 0, 100))
            .await
            .expect("short lease");
        repository
            .acquire_all(request_for("task", "attempt-a", &["r2"], 0, 200))
            .await
            .expect("surviving lease");
        repository
            .acquire_all(request_for("task", "attempt-b", &["r1"], 100, 300))
            .await
            .expect("take one resource");
        assert!(matches!(
            repository
                .renew_all(request_for("task", "attempt-a", &["r1", "r2"], 100, 400))
                .await,
            Err(LockError::NotOwner { ref key, .. }) if key == "r1"
        ));
        assert_eq!(expiry(&repository, "r1").await, 300);
        assert_eq!(expiry(&repository, "r2").await, 200);
    }

    #[tokio::test]
    async fn renewal_updates_the_complete_owned_set() {
        let (repository, _temp) = repository().await;
        seed_attempt(&repository, "task", "attempt-a", None).await;
        repository
            .acquire_all(request_for("task", "attempt-a", &["r1", "r2"], 0, 100))
            .await
            .expect("acquire set");
        let renewed = repository
            .renew_all(request_for("task", "attempt-a", &["r1", "r2"], 50, 300))
            .await
            .expect("renew set");
        assert_eq!(renewed.len(), 2);
        assert_eq!(expiry(&repository, "r1").await, 300);
        assert_eq!(expiry(&repository, "r2").await, 300);
    }

    #[tokio::test]
    async fn renewal_and_takeover_are_serialized_without_a_stale_success() {
        for _ in 0..8 {
            let (repository, _temp) = repository().await;
            seed_attempt(&repository, "task", "attempt-a", None).await;
            seed_attempt(&repository, "task", "attempt-b", None).await;
            repository
                .acquire_all(request_for("task", "attempt-a", &["resource"], 0, 100))
                .await
                .expect("expiring lease");
            let renew =
                repository.renew_all(request_for("task", "attempt-a", &["resource"], 100, 300));
            let takeover =
                repository.acquire_all(request_for("task", "attempt-b", &["resource"], 100, 400));
            let (renewed, acquired) = tokio::join!(renew, takeover);
            assert!(matches!(
                renewed,
                Err(LockError::LeaseExpired { .. } | LockError::NotOwner { .. })
            ));
            acquired.expect("takeover wins after the expired lease");
            let owner = sqlx::query_scalar::<_, String>(
                "SELECT owner_attempt_id FROM resource_locks WHERE key = 'resource'",
            )
            .fetch_one(&repository.pool)
            .await
            .expect("single owner");
            assert_eq!(owner, "attempt-b");
        }
    }
}

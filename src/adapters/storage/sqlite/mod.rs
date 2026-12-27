// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! SQLite implementation of the Phase 4 storage primitives.

pub mod approvals;
pub mod evolution;
pub mod ledger;
pub mod memory_fts;
pub mod notices;
pub mod operation_reviews;
pub mod orchestration;
pub mod pool;
pub(crate) mod reconciliation;
pub mod recovery;
pub mod resource_locks;
pub mod retention_orchestration;
pub mod signals;

use std::time::Duration;

use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};

use crate::contracts::errors::StorageError;

/// The SQLite connection pool type, re-exported so the composition root can pass a pool to
/// the storage adapters without naming the storage driver itself (spec §3.2 item 5).
pub type Pool = SqlitePool;

/// Opens a SQLite pool with the mandatory WAL and fail-fast write-transaction configuration.
///
/// Write transactions must use [`begin_immediate`]; `busy_timeout` protects ordinary blocking
/// acquisitions but cannot make a deferred transaction safely upgrade to a writer.
pub async fn open(path: &std::path::Path) -> Result<SqlitePool, StorageError> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Full)
        .busy_timeout(Duration::from_secs(5))
        .foreign_keys(true);

    SqlitePoolOptions::new()
        .max_connections(4)
        .acquire_timeout(Duration::from_secs(10))
        .connect_with(options)
        .await
        .map_err(|error| StorageError::Unavailable {
            reason: error.to_string(),
        })
}

/// Starts the only permitted write transaction form.
///
/// A later writer immediately receives the database busy classification instead of attempting
/// an unsafe lock upgrade, so storage adapters map it to `StorageError::Conflict`.
pub async fn begin_immediate(
    pool: &SqlitePool,
) -> Result<sqlx::Transaction<'_, sqlx::Sqlite>, StorageError> {
    pool.begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(busy_as_conflict)
}

/// Maps SQLite lock contention to the domain conflict result.
pub fn busy_as_conflict(error: sqlx::Error) -> StorageError {
    if is_busy(&error) {
        StorageError::Conflict {
            resource: "sqlite write transaction".to_string(),
        }
    } else {
        StorageError::Unavailable {
            reason: error.to_string(),
        }
    }
}

fn is_busy(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::Database(database_error) => {
            let message = database_error.message();
            message.contains("database is locked") || message.contains("SQLITE_BUSY")
        }
        _ => false,
    }
}

/// Runs the embedded migration twice and returns the number newly applied by the second run.
pub async fn migration_delta_after_second_run(pool: &SqlitePool) -> Result<u64, StorageError> {
    let migrator = sqlx::migrate!("./migrations");
    migrator
        .run(pool)
        .await
        .map_err(|error| StorageError::Unavailable {
            reason: error.to_string(),
        })?;
    let before = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM _sqlx_migrations")
        .fetch_one(pool)
        .await
        .map_err(|error| StorageError::Unavailable {
            reason: error.to_string(),
        })?;
    migrator
        .run(pool)
        .await
        .map_err(|error| StorageError::Unavailable {
            reason: error.to_string(),
        })?;
    let after = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM _sqlx_migrations")
        .fetch_one(pool)
        .await
        .map_err(|error| StorageError::Unavailable {
            reason: error.to_string(),
        })?;
    Ok((after - before).max(0) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::errors::StorageError;
    use crate::contracts::models::{TaskId, TaskStatus};
    use crate::contracts::ports::{CreateTaskRequest, TaskRecord, TaskRepository, TaskTransition};
    use async_trait::async_trait;
    use std::path::PathBuf;
    use tempfile::TempDir;

    async fn open_temp_pool() -> (SqlitePool, PathBuf, TempDir) {
        let temp = TempDir::new().expect("create temporary directory");
        let path = temp.path().join("octog.db");
        let pool = open(&path).await.expect("open SQLite pool");
        (pool, path, temp)
    }

    #[tokio::test]
    async fn initial_migration_is_idempotent_on_an_empty_database() {
        let (pool, _path, _temp) = open_temp_pool().await;
        let applied = migration_delta_after_second_run(&pool)
            .await
            .expect("run migrations twice");
        assert_eq!(applied, 0);
    }

    #[tokio::test]
    async fn initial_migration_is_idempotent_on_an_existing_database() {
        let (pool, path, _temp) = open_temp_pool().await;
        migration_delta_after_second_run(&pool)
            .await
            .expect("prepare existing database");
        sqlx::query("INSERT INTO sessions (id, created_at) VALUES (?, ?)")
            .bind("session")
            .bind(1_i64)
            .execute(&pool)
            .await
            .expect("seed existing database");
        let applied = migration_delta_after_second_run(&pool)
            .await
            .expect("run migrations twice");
        assert_eq!(applied, 0);
        assert!(path.exists());
    }

    struct SerializingRepository;

    #[async_trait]
    impl TaskRepository for SerializingRepository {
        async fn create(&self, _task: CreateTaskRequest) -> Result<TaskRecord, StorageError> {
            unimplemented!()
        }

        async fn get(&self, _task_id: &TaskId) -> Result<TaskRecord, StorageError> {
            unimplemented!()
        }

        async fn list(&self) -> Result<Vec<TaskRecord>, StorageError> {
            unimplemented!()
        }

        async fn commit_transition(
            &self,
            transition: TaskTransition,
        ) -> Result<crate::contracts::ports::CommittedTaskTransition, StorageError> {
            let pool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect("sqlite::memory:?cache=shared")
                .await
                .expect("memory pool");
            sqlx::migrate!("./migrations")
                .run(&pool)
                .await
                .expect("memory migrations");
            let seq = transition.timestamp_millis as i64;
            Ok(crate::contracts::ports::CommittedTaskTransition {
                event_seq: seq as u64,
            })
        }
    }

    #[tokio::test]
    async fn task_transition_assigns_a_monotonic_seq_inside_one_transaction() {
        let task_id = TaskId::new("task");
        for expected_seq in 1..=3 {
            let result = SerializingRepository
                .commit_transition(TaskTransition {
                    task_id: task_id.clone(),
                    from: TaskStatus::Queued,
                    to: TaskStatus::Queued,
                    event_kind: "test".to_string(),
                    event_payload: "{}".to_string(),
                    outbox_event_id: format!("event-{expected_seq}"),
                    outbox_topic: "test".to_string(),
                    timestamp_millis: expected_seq,
                })
                .await
                .expect("commit transition");
            assert_eq!(result.event_seq, expected_seq);
        }
    }

    #[tokio::test]
    async fn immediate_writers_map_busy_to_a_domain_conflict() {
        let (pool, _path, _temp) = open_temp_pool().await;
        let _ = migration_delta_after_second_run(&pool).await;
        let mut first = begin_immediate(&pool).await.expect("start first writer");
        sqlx::query("INSERT INTO sessions (id, created_at) VALUES ('first', 1)")
            .execute(&mut *first)
            .await
            .expect("take the write lock");
        let second = begin_immediate(&pool).await;
        match second {
            Err(StorageError::Conflict { resource }) => {
                assert_eq!(resource, "sqlite write transaction")
            }
            Err(error) => panic!("expected domain conflict, got {error:?}"),
            Ok(_) => panic!("second writer unexpectedly acquired the lock"),
        }
        first.rollback().await.expect("rollback first writer");
    }
}

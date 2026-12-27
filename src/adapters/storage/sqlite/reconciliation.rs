// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Recovery evidence and the bounded read projection for RFC 0095.

use sqlx::{SqliteConnection, SqlitePool};

use super::busy_as_conflict;
use crate::contracts::errors::StorageError;
use crate::contracts::models::{AttemptId, OperationId, TaskId};
use crate::contracts::reconciliation::{Candidate, CandidateSource};
use crate::kernel::json_digest::canonical_sha256;

// Apply the same exclusion rules before cleanup, during selection and under the review lock.
// A recovered child or parent can also be held by orchestration. Only a running root without
// pending approvals and with one unresolved operation can establish a recovery witness.
macro_rules! eligible {
    () => {
        "SELECT o.id, o.task_id, o.attempt_id, o.tool_name, o.args_hash, o.idempotency_key,
            o.created_at, t.updated_at AS suspended_at
    FROM operations o
    JOIN tasks t ON t.id=o.task_id
    JOIN attempts a ON a.id=o.attempt_id AND a.task_id=t.id
    WHERE t.status='needs_human_check'
      AND o.status='Unknown' AND o.review_status='Unreviewed'
      AND o.idempotency_key IS NOT NULL AND length(trim(o.idempotency_key))>0
      AND length(trim(o.tool_name))>0 AND length(trim(o.args_hash))>0
      AND NOT EXISTS (SELECT 1 FROM operations other
          WHERE other.task_id=t.id AND other.id<>o.id
          AND other.status NOT IN ('Succeeded','Failed'))
      AND NOT EXISTS (SELECT 1 FROM approvals WHERE task_id=t.id AND status='requested')
      AND NOT EXISTS (SELECT 1 FROM subtasks WHERE task_id=t.id OR parent_task_id=t.id)
      AND NOT EXISTS (SELECT 1 FROM dispatches WHERE child_task_id=t.id OR parent_task_id=t.id)"
    };
}

#[derive(sqlx::FromRow)]
struct Original {
    id: String,
    task_id: String,
    attempt_id: String,
    tool_name: String,
    args_hash: String,
    idempotency_key: String,
    created_at: i64,
}

impl Original {
    fn digest(&self) -> String {
        canonical_sha256(&serde_json::json!([
            "octog.recovery.v1",
            self.id,
            self.task_id,
            self.attempt_id,
            self.tool_name,
            self.args_hash,
            self.idempotency_key,
            self.created_at
        ]))
    }
}

/// Before startup discards obsolete approvals, record a digest of the sole cause.
/// Never persist the external correlation key in task events or the Outbox.
pub(super) async fn witness(
    db: &mut SqliteConnection,
    task: &TaskId,
) -> Result<Option<String>, StorageError> {
    let original = sqlx::query_as::<_, Original>(concat!(eligible!(), " AND o.task_id=?"))
        .bind(task.as_str())
        .fetch_optional(db)
        .await
        .map_err(busy_as_conflict)?;
    Ok(original.map(|row| row.digest()))
}

#[derive(sqlx::FromRow)]
struct Snapshot {
    #[sqlx(flatten)]
    original: Original,
    seq: i64,
    payload: String,
}

impl Snapshot {
    fn validated(self) -> Option<Candidate> {
        let original = self.original;
        let event: serde_json::Value = serde_json::from_str(&self.payload).ok()?;
        if event
            != serde_json::json!({
                "task_id":original.task_id, "from":"running", "to":"needs_human_check",
                "reason":"uncertain_operation", "sole_operation_digest":original.digest()
            })
        {
            return None;
        }
        Some(Candidate {
            operation_id: OperationId::new(original.id),
            task_id: TaskId::new(original.task_id),
            attempt_id: AttemptId::new(original.attempt_id),
            tool_name: original.tool_name,
            args_hash: original.args_hash,
            idempotency_key: original.idempotency_key,
            created_at_millis: original.created_at,
            suspension_seq: self.seq,
        })
    }
}

macro_rules! snapshot_query {
    ($filter:literal) => {
    concat!("SELECT o.*, e.seq, e.payload FROM (", eligible!(), ") o
        JOIN task_events e ON e.task_id=o.task_id
        WHERE e.kind='reconciled' AND e.created_at=o.suspended_at
          AND CASE WHEN json_valid(e.payload) THEN json_type(e.payload, '$.sole_operation_digest')='text' ELSE 0 END
          AND e.seq=(SELECT MAX(seq) FROM task_events WHERE task_id=e.task_id) ", $filter)
    };
}

/// Reconfirm the exact original operation and suspension before any write.
pub(super) async fn still_eligible(
    db: &mut SqliteConnection,
    candidate: &Candidate,
) -> Result<bool, StorageError> {
    let current = sqlx::query_as::<_, Snapshot>(snapshot_query!("AND o.id=?"))
        .bind(candidate.operation_id.as_str())
        .fetch_optional(db)
        .await
        .map_err(busy_as_conflict)?;
    Ok(current.and_then(Snapshot::validated).as_ref() == Some(candidate))
}

/// SQLite candidate reader with no review or execution capability.
pub struct SqliteCandidates(pub(crate) SqlitePool);

#[async_trait::async_trait]
impl CandidateSource for SqliteCandidates {
    async fn candidates(
        &self,
        tools: &[String],
        limit: usize,
    ) -> Result<Vec<Candidate>, StorageError> {
        if tools.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let rows = sqlx::query_as::<_, Snapshot>(snapshot_query!(
            "AND o.tool_name IN (SELECT value FROM json_each(?))
             ORDER BY o.created_at, o.id LIMIT ?"
        ))
        .bind(serde_json::json!(tools).to_string())
        .bind(limit.min(32) as i64)
        .fetch_all(&self.0)
        .await
        .map_err(busy_as_conflict)?;
        Ok(rows.into_iter().filter_map(Snapshot::validated).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::storage::sqlite::{
        ledger::SqliteStartupReconciliation, migration_delta_after_second_run, open,
    };

    #[tokio::test]
    async fn projection_limits_after_filtering_and_preserves_the_recovery_witness() {
        let dir = tempfile::tempdir().unwrap();
        let pool = open(&dir.path().join("octog.db")).await.unwrap();
        migration_delta_after_second_run(&pool).await.unwrap();
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO sessions(id,created_at) VALUES ('s',0);
             WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<33)
             INSERT INTO tasks(id,status,created_at,updated_at)
             SELECT printf('task-%02d',i),'running',1,1 FROM n;
             INSERT INTO attempts(id,task_id,session_id,reason,started_at)
             SELECT id,id,'s','initial',1 FROM tasks;
             INSERT INTO operations(id,task_id,attempt_id,status,tool_name,args_hash,idempotency_key,created_at)
             SELECT id,id,id,'Executing',CASE WHEN id='task-00' THEN 'unbound' ELSE 'publish' END,
               'hash','key',CASE WHEN id='task-33' THEN 1 ELSE 2 END FROM tasks;"
        ).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        let recovery = SqliteStartupReconciliation::new(pool.clone());
        recovery.startup_reconciliation_at(3).await.unwrap();
        let source = SqliteCandidates(pool.clone());
        let tools = vec!["publish".to_string()];
        let rows = source.candidates(&tools, usize::MAX).await.unwrap();
        assert_eq!(rows.len(), 32);
        assert_eq!(rows[0].operation_id.as_str(), "task-33");
        assert_eq!(rows[1].operation_id.as_str(), "task-01");
        assert_eq!(rows[31].operation_id.as_str(), "task-31");
        recovery.startup_reconciliation_at(4).await.unwrap();
        assert!(source.candidates(&tools, 1).await.unwrap() == rows[..1]);
        sqlx::query("UPDATE task_events SET payload='{}' WHERE task_id='task-33'")
            .execute(&pool)
            .await
            .unwrap();
        let fresh = source.candidates(&tools, 32).await.unwrap();
        assert_eq!(fresh.len(), 32);
        assert_eq!(fresh[31].operation_id.as_str(), "task-32");
        assert!(
            !still_eligible(&mut *pool.acquire().await.unwrap(), &rows[0])
                .await
                .unwrap()
        );
    }
}

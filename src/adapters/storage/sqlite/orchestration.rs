// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! SQLite child-Task orchestration (RFC 0006 §2.1–2.4).
//!
//! Every write path is one `BEGIN IMMEDIATE` transaction. Per-parent causal order (RFC §3.3)
//! is a monotonic sequence taken inside the transaction that writes, so a reader that observes
//! `seq` N has observed every orchestration write of that parent up to N.

use async_trait::async_trait;
use sqlx::SqlitePool;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use super::begin_immediate;
use super::ledger::{map_row, write_event, write_outbox};
use crate::contracts::errors::StorageError;
use crate::contracts::models::{AttemptId, OperationId, TaskId, TaskStatus};
use crate::contracts::orchestration::{
    AuthorizationDecision, AuthorizationOutcome, AuthorizationRefusal, CreateChildOutcome,
    CreateChildRefusal, CreateChildRequest, DeliveryOutcome, DispatchRecord, DispatchRefusal,
    DispatchReservation, FencedWrite, InboxDelivery, InboxEntry, InboxKind, ParentWait,
    ParentWaitRepository, ParkOutcome, ProcessEvidence, ProcessStopEvidence, Purpose,
    ReviewRefusal, ReviewResult, ReviewSnapshot, ReviewSnapshotRepository, StandingAuthorization,
    StandingAuthorizationStore, StopVerdict, StopVerdictReason, SubTaskLineage, SubTaskRepository,
    TimeoutOutcome, WakeOutcome, WorktreeBaseline, WorktreeBaselineRepository, WorktreeRecord,
    WorktreeRecordStore,
};
use crate::contracts::ports::{CancellationDispatch, OperationOutcome};

fn unavailable(error: impl std::fmt::Display) -> StorageError {
    StorageError::Unavailable {
        reason: error.to_string(),
    }
}

fn millis(value: u64, field: &str) -> Result<i64, StorageError> {
    i64::try_from(value).map_err(|_| StorageError::PreconditionFailed {
        reason: format!("{field} exceeds the SQLite integer range"),
    })
}

/// Takes the next per-parent causal sequence value inside the caller's transaction.
async fn next_seq(
    tx: &mut sqlx::SqliteConnection,
    parent_task_id: &TaskId,
) -> Result<u64, StorageError> {
    sqlx::query(
        "INSERT INTO orchestration_seq (parent_task_id, last_seq) VALUES (?, 1)
         ON CONFLICT(parent_task_id) DO UPDATE SET last_seq = last_seq + 1",
    )
    .bind(parent_task_id.as_str())
    .execute(&mut *tx)
    .await
    .map_err(map_row)?;
    let seq = sqlx::query_scalar::<_, i64>(
        "SELECT last_seq FROM orchestration_seq WHERE parent_task_id = ?",
    )
    .bind(parent_task_id.as_str())
    .fetch_one(&mut *tx)
    .await
    .map_err(map_row)?;
    u64::try_from(seq).map_err(|_| StorageError::Corrupt {
        reason: "orchestration sequence is negative".to_string(),
    })
}

fn require_purpose(value: &str) -> Result<Purpose, StorageError> {
    Purpose::parse(value).ok_or_else(|| StorageError::PreconditionFailed {
        reason: format!("unknown purpose `{value}`"),
    })
}

/// `(task_id, parent_task_id, parent_attempt_id, root_task_id, title, agent, purpose,
/// snapshot_hash, prompt)` as read from `subtasks`.
type LineageRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
);

fn parse_lineage_row(row: LineageRow) -> Result<SubTaskLineage, StorageError> {
    let (
        task_id,
        parent_task_id,
        parent_attempt_id,
        root_task_id,
        title,
        agent,
        purpose,
        snapshot_hash,
        prompt,
    ) = row;
    Ok(SubTaskLineage {
        task_id: TaskId::new(task_id),
        parent_task_id: TaskId::new(parent_task_id),
        parent_attempt_id: AttemptId::new(parent_attempt_id),
        root_task_id: TaskId::new(root_task_id),
        title,
        agent,
        purpose: require_purpose(&purpose)?,
        snapshot_hash,
        prompt,
    })
}

/// SQLite lineage, dispatch and quota adapter.
#[derive(Debug, Clone)]
pub struct SqliteSubTaskRepository {
    pool: SqlitePool,
}

impl SqliteSubTaskRepository {
    /// Builds the adapter over an already-migrated pool.
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Fenced dispatch completion inside a caller-owned transaction.
    ///
    /// Performs no commit or rollback: the caller decides. Returns `Rejected` without having
    /// written anything when the token or the Operation state no longer match. An `Unknown`
    /// Operation is accepted only when `accept_unknown` is set: startup reconciliation moves
    /// every in-flight dispatch there, and a cancellation that has confirmed the stop is the
    /// one path that may still close it. A reviewed `Unknown` is never rewritten.
    pub(super) async fn complete_dispatch_in(
        tx: &mut sqlx::SqliteConnection,
        operation_id: &OperationId,
        fencing_token: u64,
        outcome: OperationOutcome,
        timestamp_millis: u64,
        accept_unknown: bool,
    ) -> Result<FencedWrite, StorageError> {
        let now = millis(timestamp_millis, "timestamp_millis")?;
        let token = i64::try_from(fencing_token).map_err(|_| StorageError::PreconditionFailed {
            reason: "fencing token exceeds the SQLite integer range".to_string(),
        })?;
        // The dispatch row is the token issuer: the write is fenced on (operation, token) in
        // one conditional statement, so a stale Attempt can never race a newer one through.
        let current = sqlx::query_scalar::<_, i64>(
            "SELECT fencing_token FROM dispatches WHERE operation_id = ?",
        )
        .bind(operation_id.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_row)?;
        if current != Some(token) {
            return Ok(FencedWrite::Rejected);
        }
        let updated = if accept_unknown {
            sqlx::query(
                "UPDATE operations SET status = ?, completed_at = ?
                 WHERE id = ? AND status IN ('Executing', 'Unknown') AND review_status = 'Unreviewed'",
            )
        } else {
            sqlx::query(
                "UPDATE operations SET status = ?, completed_at = ?
                 WHERE id = ? AND status = 'Executing'",
            )
        }
        .bind(outcome.as_str())
        .bind(now)
        .bind(operation_id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(map_row)?
        .rows_affected();
        if updated != 1 {
            // Manual closure already settled the parent-owned operation. A
            // confirmed stop may close its dangling child attempt, but must
            // preserve the Unknown outcome and its human review.
            if !accept_unknown {
                return Ok(FencedWrite::Rejected);
            }
            let closed = sqlx::query(
                "UPDATE attempts SET ended_at = ? WHERE id = ? AND ended_at IS NULL
                 AND EXISTS (SELECT 1 FROM operations WHERE id = ?
                             AND status = 'Unknown' AND review_status = 'ManuallyClosed')",
            )
            .bind(now)
            .bind(format!("attempt-{}", operation_id.as_str()))
            .bind(operation_id.as_str())
            .execute(&mut *tx)
            .await
            .map_err(map_row)?;
            return Ok(if closed.rows_affected() == 1 {
                FencedWrite::Committed
            } else {
                FencedWrite::Rejected
            });
        }
        let (parent, child) = sqlx::query_as::<_, (String, String)>(
            "SELECT parent_task_id, child_task_id FROM dispatches WHERE operation_id = ?",
        )
        .bind(operation_id.as_str())
        .fetch_one(&mut *tx)
        .await
        .map_err(map_row)?;
        // The child Attempt opened by `reserve_dispatch` ends with its dispatch, under the same
        // token: a later dispatch of the child is no longer Busy, and a late write of the old
        // Attempt is still fenced out by the token check above.
        sqlx::query(
            "UPDATE attempts SET ended_at = ?
             WHERE id = ? AND ended_at IS NULL",
        )
        .bind(now)
        .bind(format!("attempt-{}", operation_id.as_str()))
        .execute(&mut *tx)
        .await
        .map_err(map_row)?;
        let payload = serde_json::json!({
            "operation_id": operation_id.as_str(),
            "child_task_id": child,
            "status": outcome.as_str(),
            "fencing_token": fencing_token,
        })
        .to_string();
        write_event(tx, &TaskId::new(parent), "dispatch_finished", &payload, now).await?;
        Ok(FencedWrite::Committed)
    }
}

#[async_trait]
impl SubTaskRepository for SqliteSubTaskRepository {
    async fn create_child(
        &self,
        request: CreateChildRequest,
    ) -> Result<CreateChildOutcome, CreateChildRefusal> {
        let lineage = request.lineage;
        if lineage.title.trim().is_empty() || lineage.agent.trim().is_empty() {
            return Err(CreateChildRefusal::Storage(
                StorageError::PreconditionFailed {
                    reason: "child title and agent must not be empty".to_string(),
                },
            ));
        }
        let mut tx = begin_immediate(&self.pool).await?;
        let now = millis(request.timestamp_millis, "timestamp_millis")?;

        let parent_running = sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ? AND status = 'running')",
        )
        .bind(lineage.parent_task_id.as_str())
        .fetch_one(&mut *tx)
        .await
        .map_err(map_row)?;
        if parent_running != 1 {
            tx.rollback().await.map_err(unavailable)?;
            return Err(CreateChildRefusal::ParentNotRunning);
        }

        // Quota is per parent Attempt and survives restart. It is read and decremented in
        // the same transaction as the child creation, so two concurrent senders cannot both
        // take the last slot.
        let used = sqlx::query_scalar::<_, i64>(
            "SELECT used FROM dispatch_quota WHERE parent_task_id = ? AND parent_attempt_id = ?",
        )
        .bind(lineage.parent_task_id.as_str())
        .bind(lineage.parent_attempt_id.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_row)?
        .unwrap_or(0);
        let limit = i64::from(request.quota_limit);
        if used >= limit {
            tx.rollback().await.map_err(unavailable)?;
            return Err(CreateChildRefusal::QuotaExhausted {
                used: u32::try_from(used).unwrap_or(u32::MAX),
                limit: request.quota_limit,
            });
        }

        let existing = sqlx::query_as::<_, LineageRow>(
            "SELECT task_id, parent_task_id, parent_attempt_id, root_task_id, title, agent, purpose, snapshot_hash, prompt
             FROM subtasks WHERE parent_task_id = ? AND title = ?",
        )
        .bind(lineage.parent_task_id.as_str())
        .bind(&lineage.title)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_row)?;

        if let Some(row) = existing {
            let existing = parse_lineage_row(row)?;
            // Re-entering an existing slot is still one dispatch of the parent Attempt
            // (RFC §2.2: the quota counts dispatches, not distinct children), so it is
            // charged like a creation. The `agent` attribute of the slot is not rewritten:
            // the slot is addressed by `(parent, title)`.
            sqlx::query(
                "INSERT INTO dispatch_quota (parent_task_id, parent_attempt_id, used) VALUES (?, ?, 1)
                 ON CONFLICT(parent_task_id, parent_attempt_id)
                 DO UPDATE SET used = used + 1",
            )
            .bind(lineage.parent_task_id.as_str())
            .bind(lineage.parent_attempt_id.as_str())
            .execute(&mut *tx)
            .await
            .map_err(map_row)?;
            let seq = next_seq(&mut tx, &lineage.parent_task_id).await?;
            let payload = serde_json::json!({
                "child_task_id": existing.task_id.as_str(),
                "title": lineage.title,
                "agent": lineage.agent,
                "purpose": lineage.purpose.as_str(),
                "seq": seq,
                "reattempt": true,
            })
            .to_string();
            write_event(
                &mut tx,
                &lineage.parent_task_id,
                "child_created",
                &payload,
                now,
            )
            .await?;
            write_outbox(
                &mut tx,
                Some(&format!(
                    "child-reattempt-{}-{}",
                    lineage.parent_task_id.as_str(),
                    seq
                )),
                Some("task.orchestration"),
                &payload,
                now,
            )
            .await?;
            tx.commit().await.map_err(unavailable)?;
            return Ok(CreateChildOutcome::Existing(existing));
        }

        // A legacy slot above keeps its existing identity, including all foreign keys.
        if !lineage.task_id.is_valid() {
            return Err(StorageError::PreconditionFailed {
                reason: "invalid child task ID".to_string(),
            }
            .into());
        }
        let inserted = sqlx::query(
            "INSERT INTO tasks (id, status, updated_at, created_at) VALUES (?, 'queued', ?, ?)",
        )
        .bind(lineage.task_id.as_str())
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await;
        if let Err(error) = inserted {
            return Err(map_row(error).into());
        }
        let inserted = sqlx::query(
            "INSERT INTO subtasks
             (task_id, parent_task_id, parent_attempt_id, root_task_id, title, agent, purpose,
              snapshot_hash, prompt, created_at_millis)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(lineage.task_id.as_str())
        .bind(lineage.parent_task_id.as_str())
        .bind(lineage.parent_attempt_id.as_str())
        .bind(lineage.root_task_id.as_str())
        .bind(&lineage.title)
        .bind(&lineage.agent)
        .bind(lineage.purpose.as_str())
        .bind(&lineage.snapshot_hash)
        .bind(&lineage.prompt)
        .bind(now)
        .execute(&mut *tx)
        .await;
        if let Err(error) = inserted {
            return Err(map_row(error).into());
        }
        sqlx::query(
            "INSERT INTO dispatch_quota (parent_task_id, parent_attempt_id, used) VALUES (?, ?, 1)
             ON CONFLICT(parent_task_id, parent_attempt_id)
             DO UPDATE SET used = used + 1",
        )
        .bind(lineage.parent_task_id.as_str())
        .bind(lineage.parent_attempt_id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(map_row)?;
        let seq = next_seq(&mut tx, &lineage.parent_task_id).await?;
        let payload = serde_json::json!({
            "child_task_id": lineage.task_id.as_str(),
            "title": lineage.title,
            "agent": lineage.agent,
            "purpose": lineage.purpose.as_str(),
            "seq": seq,
        })
        .to_string();
        write_event(
            &mut tx,
            &lineage.parent_task_id,
            "child_created",
            &payload,
            now,
        )
        .await?;
        write_outbox(
            &mut tx,
            Some(&format!("child-created-{}", lineage.task_id.as_str())),
            Some("task.orchestration"),
            &payload,
            now,
        )
        .await?;
        tx.commit().await.map_err(unavailable)?;
        Ok(CreateChildOutcome::Created(lineage))
    }

    async fn lineage(
        &self,
        child_task_id: &TaskId,
    ) -> Result<Option<SubTaskLineage>, StorageError> {
        let row = sqlx::query_as::<_, LineageRow>(
            "SELECT task_id, parent_task_id, parent_attempt_id, root_task_id, title, agent, purpose, snapshot_hash, prompt
             FROM subtasks WHERE task_id = ?",
        )
        .bind(child_task_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(map_row)?;
        row.map(parse_lineage_row).transpose()
    }

    async fn children(&self, parent_task_id: &TaskId) -> Result<Vec<SubTaskLineage>, StorageError> {
        let rows = sqlx::query_as::<_, LineageRow>(
            "SELECT task_id, parent_task_id, parent_attempt_id, root_task_id, title, agent, purpose, snapshot_hash, prompt
             FROM subtasks WHERE parent_task_id = ? ORDER BY created_at_millis, task_id",
        )
        .bind(parent_task_id.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(map_row)?;
        rows.into_iter().map(parse_lineage_row).collect()
    }

    async fn quota_used(
        &self,
        parent_task_id: &TaskId,
        parent_attempt_id: &AttemptId,
    ) -> Result<u32, StorageError> {
        let used = sqlx::query_scalar::<_, i64>(
            "SELECT used FROM dispatch_quota WHERE parent_task_id = ? AND parent_attempt_id = ?",
        )
        .bind(parent_task_id.as_str())
        .bind(parent_attempt_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(map_row)?
        .unwrap_or(0);
        u32::try_from(used).map_err(|_| StorageError::Corrupt {
            reason: "dispatch quota is negative".to_string(),
        })
    }

    async fn reserve_dispatch(
        &self,
        dispatch: DispatchRecord,
        session_id: String,
        engine_id: String,
        quota_limit: u32,
        timestamp_millis: u64,
    ) -> Result<DispatchReservation, DispatchRefusal> {
        let mut tx = begin_immediate(&self.pool)
            .await
            .map_err(DispatchRefusal::Storage)?;
        let now = millis(timestamp_millis, "timestamp_millis").map_err(DispatchRefusal::Storage)?;

        let parent_running = sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ? AND status = 'running')",
        )
        .bind(dispatch.parent_task_id.as_str())
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| DispatchRefusal::Storage(map_row(error)))?;
        if parent_running != 1 {
            tx.rollback()
                .await
                .map_err(unavailable)
                .map_err(DispatchRefusal::Storage)?;
            return Err(DispatchRefusal::ParentNotRunning);
        }

        // Two-plane rule (RFC §2.2): a previous Attempt of the child that is not ended yet
        // means the child is Busy; the dispatch is refused immediately, never queued.
        let live_attempt = sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM attempts WHERE task_id = ? AND ended_at IS NULL)",
        )
        .bind(dispatch.child_task_id.as_str())
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| DispatchRefusal::Storage(map_row(error)))?;
        if live_attempt == 1 {
            tx.rollback()
                .await
                .map_err(unavailable)
                .map_err(DispatchRefusal::Storage)?;
            return Err(DispatchRefusal::Busy {
                child_task_id: dispatch.child_task_id,
            });
        }

        let fencing_token = i64::try_from(dispatch.fencing_token).map_err(|_| {
            DispatchRefusal::Storage(StorageError::PreconditionFailed {
                reason: "fencing token exceeds the SQLite integer range".to_string(),
            })
        })?;
        // A clock rollback must not start a worker whose evidence would be
        // rejected as stale. Check before opening the attempt or issuing work.
        let stale = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM dispatches WHERE child_task_id = ? AND fencing_token >= ?)",
        )
        .bind(dispatch.child_task_id.as_str())
        .bind(fencing_token)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_row)?;
        if stale {
            tx.rollback().await.map_err(unavailable)?;
            return Err(StorageError::Conflict {
                resource: format!("dispatch for task {}", dispatch.child_task_id),
            }
            .into());
        }

        // The child Attempt opens in the same transaction as its dispatch: the two-plane rule
        // above keys on an open Attempt, so a second dispatch of the same child is Busy from
        // here on, and a crash before the worker starts leaves a visible open Attempt.
        let attempt_id = format!("attempt-{}", dispatch.operation_id.as_str());
        sqlx::query(
            "INSERT INTO sessions (id, created_at) VALUES (?, ?)
             ON CONFLICT(id) DO NOTHING",
        )
        .bind(&session_id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|error| DispatchRefusal::Storage(map_row(error)))?;
        sqlx::query(
            "INSERT INTO attempts (id, task_id, session_id, reason, started_at)
             VALUES (?, ?, ?, 'dispatch', ?)",
        )
        .bind(&attempt_id)
        .bind(dispatch.child_task_id.as_str())
        .bind(&session_id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|error| DispatchRefusal::Storage(map_row(error)))?;
        let running = sqlx::query(
            "UPDATE tasks SET status = 'running', updated_at = ? WHERE id = ? AND status = 'queued'",
        )
        .bind(now)
        .bind(dispatch.child_task_id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(|error| DispatchRefusal::Storage(map_row(error)))?;
        if running.rows_affected() != 1 {
            tx.rollback()
                .await
                .map_err(unavailable)
                .map_err(DispatchRefusal::Storage)?;
            return Err(DispatchRefusal::Busy {
                child_task_id: dispatch.child_task_id,
            });
        }

        let used = sqlx::query_scalar::<_, i64>(
            "SELECT used FROM dispatch_quota WHERE parent_task_id = ? AND parent_attempt_id = ?",
        )
        .bind(dispatch.parent_task_id.as_str())
        .bind(dispatch.parent_attempt_id.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| DispatchRefusal::Storage(map_row(error)))?
        .unwrap_or(0);

        let inserted = sqlx::query(
            "INSERT INTO operations
             (id, task_id, attempt_id, status, args_hash, tool_name, session_id, claimed_at, created_at)
             VALUES (?, ?, ?, 'Executing', ?, 'sys_session_send', ?, ?, ?)",
        )
        .bind(dispatch.operation_id.as_str())
        .bind(dispatch.parent_task_id.as_str())
        .bind(dispatch.parent_attempt_id.as_str())
        .bind(dispatch.child_task_id.as_str())
        .bind(&session_id)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await;
        if let Err(error) = inserted {
            tx.rollback()
                .await
                .map_err(unavailable)
                .map_err(DispatchRefusal::Storage)?;
            return Err(DispatchRefusal::Storage(map_row(error)));
        }

        let seq = next_seq(&mut tx, &dispatch.parent_task_id)
            .await
            .map_err(DispatchRefusal::Storage)?;
        write_event(
            &mut tx,
            &dispatch.child_task_id,
            "task.running",
            r#"{"reason":"dispatch"}"#,
            now,
        )
        .await
        .map_err(DispatchRefusal::Storage)?;
        let inserted = sqlx::query(
            "INSERT INTO dispatches
             (operation_id, parent_task_id, parent_attempt_id, child_task_id, session_id,
              engine_id, fencing_token, seq, created_at_millis)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(dispatch.operation_id.as_str())
        .bind(dispatch.parent_task_id.as_str())
        .bind(dispatch.parent_attempt_id.as_str())
        .bind(dispatch.child_task_id.as_str())
        .bind(&session_id)
        .bind(&engine_id)
        .bind(fencing_token)
        .bind(seq as i64)
        .bind(now)
        .execute(&mut *tx)
        .await;
        if let Err(error) = inserted {
            tx.rollback()
                .await
                .map_err(unavailable)
                .map_err(DispatchRefusal::Storage)?;
            return Err(DispatchRefusal::Storage(map_row(error)));
        }
        let payload = serde_json::json!({
            "operation_id": dispatch.operation_id.as_str(),
            "child_task_id": dispatch.child_task_id.as_str(),
            "session_id": session_id,
            "engine_id": engine_id,
            "fencing_token": dispatch.fencing_token,
            "seq": seq,
        })
        .to_string();
        write_event(
            &mut tx,
            &dispatch.parent_task_id,
            "dispatch_executing",
            &payload,
            now,
        )
        .await
        .map_err(DispatchRefusal::Storage)?;
        write_outbox(
            &mut tx,
            Some(&format!(
                "dispatch-executing-{}",
                dispatch.operation_id.as_str()
            )),
            Some("task.orchestration"),
            &payload,
            now,
        )
        .await
        .map_err(DispatchRefusal::Storage)?;
        tx.commit()
            .await
            .map_err(unavailable)
            .map_err(DispatchRefusal::Storage)?;

        Ok(DispatchReservation {
            dispatch: DispatchRecord { seq, ..dispatch },
            quota_used: u32::try_from(used).unwrap_or(u32::MAX),
            quota_limit,
        })
    }

    async fn latest_dispatch(
        &self,
        child_task_id: &TaskId,
    ) -> Result<Option<DispatchRecord>, StorageError> {
        let row = sqlx::query_as::<_, (String, String, String, String, String, String, i64, i64)>(
            "SELECT operation_id, parent_task_id, parent_attempt_id, child_task_id,
                    session_id, engine_id, fencing_token, seq
             FROM dispatches WHERE child_task_id = ?
             ORDER BY fencing_token DESC LIMIT 1",
        )
        .bind(child_task_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(map_row)?;
        row.map(dispatch_row).transpose()
    }

    async fn dispatches(
        &self,
        parent_task_id: &TaskId,
    ) -> Result<Vec<DispatchRecord>, StorageError> {
        let rows = sqlx::query_as::<_, (String, String, String, String, String, String, i64, i64)>(
            "SELECT operation_id, parent_task_id, parent_attempt_id, child_task_id,
                    session_id, engine_id, fencing_token, seq
             FROM dispatches WHERE parent_task_id = ? ORDER BY seq ASC",
        )
        .bind(parent_task_id.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(map_row)?;
        rows.into_iter().map(dispatch_row).collect()
    }

    async fn dispatch_by_operation(
        &self,
        operation_id: &OperationId,
    ) -> Result<Option<DispatchRecord>, StorageError> {
        let row = sqlx::query_as::<_, (String, String, String, String, String, String, i64, i64)>(
            "SELECT operation_id, parent_task_id, parent_attempt_id, child_task_id,
                    session_id, engine_id, fencing_token, seq
             FROM dispatches WHERE operation_id = ?",
        )
        .bind(operation_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(map_row)?;
        row.map(dispatch_row).transpose()
    }

    async fn complete_dispatch(
        &self,
        operation_id: &OperationId,
        fencing_token: u64,
        outcome: OperationOutcome,
        timestamp_millis: u64,
    ) -> Result<FencedWrite, StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let completed = Self::complete_dispatch_in(
            &mut tx,
            operation_id,
            fencing_token,
            outcome,
            timestamp_millis,
            false,
        )
        .await?;
        if completed != FencedWrite::Committed {
            tx.rollback().await.map_err(unavailable)?;
            return Ok(completed);
        }
        tx.commit().await.map_err(unavailable)?;
        Ok(completed)
    }

    async fn record_worker_evidence(
        &self,
        operation_id: &OperationId,
        fencing_token: u64,
        evidence: ProcessEvidence,
    ) -> Result<FencedWrite, StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let token = i64::try_from(fencing_token).map_err(|_| StorageError::PreconditionFailed {
            reason: "fencing token exceeds the SQLite integer range".to_string(),
        })?;
        if evidence.operation_id != *operation_id {
            tx.rollback().await.map_err(unavailable)?;
            return Ok(FencedWrite::Rejected);
        }
        // Same fence as `complete_dispatch`: the dispatch row issues the token, and the
        // operation must still be Executing. An Unknown operation (restart reconciliation)
        // never accepts evidence, so a late worker cannot overwrite the recovery picture.
        let child_task_id = sqlx::query_scalar::<_, String>(
            "SELECT d.child_task_id FROM dispatches d
             JOIN operations o ON o.id = d.operation_id
             WHERE d.operation_id = ? AND d.fencing_token = ? AND o.status = 'Executing'
               AND NOT EXISTS (
                   SELECT 1 FROM dispatches newer WHERE newer.child_task_id = d.child_task_id
                   AND newer.fencing_token > d.fencing_token
               )",
        )
        .bind(operation_id.as_str())
        .bind(token)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_row)?;
        let Some(child_task_id) = child_task_id else {
            tx.rollback().await.map_err(unavailable)?;
            return Ok(FencedWrite::Rejected);
        };
        let now = millis(evidence.recorded_at_millis, "recorded_at_millis")?;
        // Evidence time orders observations of the same dispatch only. A new
        // dispatch is authorized by its fence, independently of clock changes.
        let written = sqlx::query(
            "INSERT INTO child_processes
             (child_task_id, operation_id, pid, process_start, tree_snapshot, recorded_at_millis)
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT(child_task_id) DO UPDATE SET
                operation_id = excluded.operation_id,
                pid = excluded.pid,
                process_start = excluded.process_start,
                tree_snapshot = excluded.tree_snapshot,
                recorded_at_millis = excluded.recorded_at_millis
             WHERE child_processes.operation_id <> excluded.operation_id
                OR child_processes.recorded_at_millis < excluded.recorded_at_millis
                OR (child_processes.recorded_at_millis = excluded.recorded_at_millis
                    AND child_processes.pid = excluded.pid
                    AND child_processes.process_start = excluded.process_start
                    AND child_processes.tree_snapshot = excluded.tree_snapshot)",
        )
        .bind(&child_task_id)
        .bind(operation_id.as_str())
        .bind(i64::from(evidence.pid))
        .bind(&evidence.process_start)
        .bind(&evidence.tree_snapshot)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(map_row)?;
        if written.rows_affected() != 1 {
            tx.rollback().await.map_err(unavailable)?;
            return Ok(FencedWrite::Rejected);
        }
        tx.commit().await.map_err(unavailable)?;
        Ok(FencedWrite::Committed)
    }
}

/// Reject stale stop results before changing the Task, even for a timeout.
/// The original worker can disappear while a new dispatch takes over the child.
pub(super) async fn cancellation_matches_in(
    tx: &mut sqlx::SqliteConnection,
    child: &TaskId,
    observed: Option<&CancellationDispatch>,
    target: TaskStatus,
) -> Result<bool, StorageError> {
    let current = sqlx::query_as::<_, (String, i64, String)>(
        "SELECT d.operation_id, d.fencing_token, o.status
         FROM dispatches d JOIN operations o ON o.id = d.operation_id
         WHERE d.child_task_id = ? ORDER BY d.fencing_token DESC LIMIT 1",
    )
    .bind(child.as_str())
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_row)?;
    let Some(dispatch) = observed else {
        return Ok(current.is_none());
    };
    let Some((operation, token, status)) = current else {
        return Ok(false);
    };
    if operation != dispatch.operation_id.as_str()
        || u64::try_from(token).ok() != Some(dispatch.fencing_token)
        || !matches!(status.as_str(), "Executing" | "Unknown")
        || worker_evidence_in(tx, child).await? != dispatch.worker
    {
        return Ok(false);
    }
    // Missing or mismatched spawn evidence only justifies suspension.
    if target == TaskStatus::Cancelled
        && dispatch
            .worker
            .as_ref()
            .is_none_or(|worker| worker.operation_id != dispatch.operation_id)
    {
        return Ok(false);
    }
    let other_attempt = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM attempts
         WHERE task_id = ? AND ended_at IS NULL AND id <> ?)",
    )
    .bind(child.as_str())
    .bind(format!("attempt-{operation}"))
    .fetch_one(&mut *tx)
    .await
    .map_err(map_row)?;
    Ok(!other_attempt)
}

fn dispatch_row(
    row: (String, String, String, String, String, String, i64, i64),
) -> Result<DispatchRecord, StorageError> {
    let (
        operation_id,
        parent_task_id,
        parent_attempt_id,
        child_task_id,
        session_id,
        engine_id,
        fencing_token,
        seq,
    ) = row;
    Ok(DispatchRecord {
        operation_id: OperationId::new(operation_id),
        parent_task_id: TaskId::new(parent_task_id),
        parent_attempt_id: AttemptId::new(parent_attempt_id),
        child_task_id: TaskId::new(child_task_id),
        session_id,
        engine_id,
        fencing_token: u64::try_from(fencing_token).map_err(|_| StorageError::Corrupt {
            reason: "fencing token is negative".to_string(),
        })?,
        seq: u64::try_from(seq).map_err(|_| StorageError::Corrupt {
            reason: "dispatch sequence is negative".to_string(),
        })?,
    })
}

// Evaluate the whole subtree under the same write lock as the parent transition.
pub(super) async fn has_pending_descendants(
    tx: &mut sqlx::SqliteConnection,
    parent: &TaskId,
) -> Result<bool, StorageError> {
    sqlx::query_scalar(
        "WITH RECURSIVE descendants(id) AS (
            SELECT task_id FROM subtasks WHERE parent_task_id = ?
            UNION
            SELECT s.task_id FROM subtasks s JOIN descendants d ON s.parent_task_id = d.id
         )
         SELECT EXISTS(SELECT 1 FROM descendants d JOIN tasks t ON t.id = d.id
                       WHERE t.status NOT IN ('completed','failed','cancelled'))",
    )
    .bind(parent.as_str())
    .fetch_one(tx)
    .await
    .map_err(map_row)
}

/// SQLite inbox adapter.
#[derive(Debug, Clone)]
pub struct SqliteAgentInbox {
    pool: SqlitePool,
}

impl SqliteAgentInbox {
    /// Builds the adapter over an already-migrated pool.
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

fn inbox_row(
    row: (String, String, String, String, i64, Option<i64>),
) -> Result<InboxEntry, StorageError> {
    let (parent_task_id, key, child_task_id, kind, seq, consumed_at) = row;
    Ok(InboxEntry {
        parent_task_id: TaskId::new(parent_task_id),
        key,
        child_task_id: TaskId::new(child_task_id),
        kind: InboxKind::parse(&kind).ok_or_else(|| StorageError::Corrupt {
            reason: format!("unknown inbox kind `{kind}`"),
        })?,
        seq: u64::try_from(seq).map_err(|_| StorageError::Corrupt {
            reason: "inbox sequence is negative".to_string(),
        })?,
        consumed_at_millis: consumed_at.map(|value| value as u64),
    })
}

impl SqliteAgentInbox {
    async fn record(
        &self,
        delivery: InboxDelivery,
        allow_wake: bool,
    ) -> Result<(DeliveryOutcome, bool), StorageError> {
        if delivery.key.trim().is_empty() {
            return Err(StorageError::PreconditionFailed {
                reason: "inbox key must not be empty".to_string(),
            });
        }
        let mut tx = begin_immediate(&self.pool).await?;
        let now = millis(delivery.timestamp_millis, "timestamp_millis")?;
        let seq = next_seq(&mut tx, &delivery.parent_task_id).await?;
        let inserted = sqlx::query(
            "INSERT INTO agent_inbox
             (parent_task_id, key, child_task_id, kind, seq, created_at_millis)
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT(parent_task_id, key) DO NOTHING",
        )
        .bind(delivery.parent_task_id.as_str())
        .bind(&delivery.key)
        .bind(delivery.child_task_id.as_str())
        .bind(delivery.kind.as_str())
        .bind(seq as i64)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(map_row)?;
        if inserted.rows_affected() != 1 {
            tx.rollback().await.map_err(unavailable)?;
            return Ok((DeliveryOutcome::Duplicate, false));
        }

        // A retry must neither lose a wake after a failed Outbox write nor wake a later
        // attempt with an old failure. Only a newly inserted entry can trigger a wake.
        let parent = &delivery.parent_task_id;
        let mut woken = false;
        if allow_wake
            && delivery.kind.wakes_parent()
            && (delivery.kind == InboxKind::Failed
                || !has_pending_descendants(&mut tx, parent).await?)
        {
            let attempt = sqlx::query_scalar::<_, String>(
                "SELECT w.parent_attempt_id FROM parent_waits w JOIN tasks t ON t.id = w.parent_task_id
                 WHERE w.parent_task_id = ? AND t.status = 'waiting_children'",
            )
            .bind(parent.as_str())
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_row)?;
            if let Some(attempt) = attempt {
                woken = SqliteParentWaitRepository::wake_in(
                    &mut tx,
                    parent,
                    &AttemptId::new(attempt),
                    delivery.timestamp_millis,
                )
                .await?
                    == WakeOutcome::Woken;
            }
        }
        tx.commit().await.map_err(unavailable)?;
        Ok((DeliveryOutcome::Delivered, woken))
    }
}

#[async_trait]
impl crate::contracts::orchestration::AgentInbox for SqliteAgentInbox {
    async fn deliver(&self, delivery: InboxDelivery) -> Result<DeliveryOutcome, StorageError> {
        self.record(delivery, false)
            .await
            .map(|(outcome, _)| outcome)
    }

    async fn deliver_and_wake(&self, delivery: InboxDelivery) -> Result<bool, StorageError> {
        self.record(delivery, true).await.map(|(_, woken)| woken)
    }

    async fn unread(&self, parent_task_id: &TaskId) -> Result<Vec<InboxEntry>, StorageError> {
        let rows = sqlx::query_as::<_, (String, String, String, String, i64, Option<i64>)>(
            "SELECT parent_task_id, key, child_task_id, kind, seq, consumed_at_millis
             FROM agent_inbox
             WHERE parent_task_id = ? AND consumed_at_millis IS NULL
             ORDER BY seq ASC",
        )
        .bind(parent_task_id.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(map_row)?;
        rows.into_iter().map(inbox_row).collect()
    }

    async fn consume(
        &self,
        parent_task_id: &TaskId,
        keys: &[String],
        consumed_at_millis: u64,
    ) -> Result<usize, StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let now = millis(consumed_at_millis, "consumed_at_millis")?;
        let mut consumed = 0;
        for key in keys {
            let updated = sqlx::query(
                "UPDATE agent_inbox SET consumed_at_millis = ?
                 WHERE parent_task_id = ? AND key = ? AND consumed_at_millis IS NULL",
            )
            .bind(now)
            .bind(parent_task_id.as_str())
            .bind(key)
            .execute(&mut *tx)
            .await
            .map_err(map_row)?
            .rows_affected();
            consumed += updated as usize;
        }
        tx.commit().await.map_err(unavailable)?;
        Ok(consumed)
    }
}

/// SQLite parent parking / wake / timeout adapter.
#[derive(Debug, Clone)]
pub struct SqliteParentWaitRepository {
    pool: SqlitePool,
}

impl SqliteParentWaitRepository {
    /// Builds the adapter over an already-migrated pool.
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    async fn wake_in(
        tx: &mut sqlx::SqliteConnection,
        parent_task_id: &TaskId,
        parent_attempt_id: &AttemptId,
        now_millis: u64,
    ) -> Result<WakeOutcome, StorageError> {
        let now = millis(now_millis, "now_millis")?;
        // Compare-and-set inside the transaction: the second writer of the same batch sees
        // the first one's result instead of racing it.
        let already = sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM parent_wakes
             WHERE parent_task_id = ? AND parent_attempt_id = ?)",
        )
        .bind(parent_task_id.as_str())
        .bind(parent_attempt_id.as_str())
        .fetch_one(&mut *tx)
        .await
        .map_err(map_row)?;
        if already == 1 {
            return Ok(WakeOutcome::AlreadyWoken);
        }
        let moved = sqlx::query(
            "UPDATE tasks SET status = 'queued', updated_at = ?
             WHERE id = ? AND status = 'waiting_children'
               AND EXISTS (SELECT 1 FROM parent_waits
                           WHERE parent_task_id = tasks.id AND parent_attempt_id = ?)",
        )
        .bind(now)
        .bind(parent_task_id.as_str())
        .bind(parent_attempt_id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(map_row)?
        .rows_affected();
        if moved != 1 {
            return Ok(WakeOutcome::NotParked);
        }
        sqlx::query(
            "INSERT INTO parent_wakes (parent_task_id, parent_attempt_id, woken_at_millis)
             VALUES (?, ?, ?)",
        )
        .bind(parent_task_id.as_str())
        .bind(parent_attempt_id.as_str())
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(map_row)?;
        let payload = serde_json::json!({
            "parent_attempt_id": parent_attempt_id.as_str(),
        })
        .to_string();
        write_event(tx, parent_task_id, "parent_woken", &payload, now).await?;
        write_outbox(
            tx,
            Some(&format!(
                "parent-woken-{}-{}",
                parent_task_id.as_str(),
                parent_attempt_id.as_str()
            )),
            Some("task.orchestration"),
            &payload,
            now,
        )
        .await?;
        Ok(WakeOutcome::Woken)
    }

    fn wait_row(row: (String, String, i64)) -> Result<ParentWait, StorageError> {
        let (parent_task_id, parent_attempt_id, deadline) = row;
        Ok(ParentWait {
            parent_task_id: TaskId::new(parent_task_id),
            parent_attempt_id: AttemptId::new(parent_attempt_id),
            deadline_millis: u64::try_from(deadline).map_err(|_| StorageError::Corrupt {
                reason: "parent wait deadline is negative".to_string(),
            })?,
        })
    }
}

#[async_trait]
impl ParentWaitRepository for SqliteParentWaitRepository {
    async fn park(
        &self,
        wait: ParentWait,
        timestamp_millis: u64,
    ) -> Result<ParkOutcome, StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let now = millis(timestamp_millis, "timestamp_millis")?;
        let moved = sqlx::query(
            "UPDATE tasks SET status = 'waiting_children', updated_at = ?
             WHERE id = ? AND status = 'running'",
        )
        .bind(now)
        .bind(wait.parent_task_id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(map_row)?
        .rows_affected();
        if moved != 1 {
            tx.rollback().await.map_err(unavailable)?;
            return Ok(ParkOutcome::NotRunning);
        }
        sqlx::query("DELETE FROM resource_locks WHERE owner_task_id = ? AND owner_attempt_id = ?")
            .bind(wait.parent_task_id.as_str())
            .bind(wait.parent_attempt_id.as_str())
            .execute(&mut *tx)
            .await
            .map_err(map_row)?;
        sqlx::query(
            "INSERT INTO parent_waits
             (parent_task_id, parent_attempt_id, deadline_millis, woken_seq, created_at_millis)
             VALUES (?, ?, ?, NULL, ?)
             ON CONFLICT(parent_task_id) DO UPDATE SET
                parent_attempt_id = excluded.parent_attempt_id,
                deadline_millis = excluded.deadline_millis,
                woken_seq = NULL",
        )
        .bind(wait.parent_task_id.as_str())
        .bind(wait.parent_attempt_id.as_str())
        .bind(millis(wait.deadline_millis, "deadline_millis")?)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(map_row)?;
        let payload = serde_json::json!({
            "parent_attempt_id": wait.parent_attempt_id.as_str(),
            "deadline_millis": wait.deadline_millis,
        })
        .to_string();
        write_event(
            &mut tx,
            &wait.parent_task_id,
            "parent_parked",
            &payload,
            now,
        )
        .await?;
        tx.commit().await.map_err(unavailable)?;
        Ok(ParkOutcome::Parked)
    }

    async fn wait(&self, parent_task_id: &TaskId) -> Result<Option<ParentWait>, StorageError> {
        let row = sqlx::query_as::<_, (String, String, i64)>(
            "SELECT parent_task_id, parent_attempt_id, deadline_millis
             FROM parent_waits WHERE parent_task_id = ?",
        )
        .bind(parent_task_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(map_row)?;
        row.map(Self::wait_row).transpose()
    }

    async fn wake(
        &self,
        parent_task_id: &TaskId,
        parent_attempt_id: &AttemptId,
        now_millis: u64,
    ) -> Result<WakeOutcome, StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let outcome = Self::wake_in(&mut tx, parent_task_id, parent_attempt_id, now_millis).await?;
        tx.commit().await.map_err(unavailable)?;
        Ok(outcome)
    }

    async fn expired(&self, now_millis: u64) -> Result<Vec<ParentWait>, StorageError> {
        let now = millis(now_millis, "now_millis")?;
        let rows = sqlx::query_as::<_, (String, String, i64)>(
            "SELECT parent_task_id, parent_attempt_id, deadline_millis
             FROM parent_waits
             WHERE deadline_millis <= ? AND woken_seq IS NULL",
        )
        .bind(now)
        .fetch_all(&self.pool)
        .await
        .map_err(map_row)?;
        rows.into_iter().map(Self::wait_row).collect()
    }

    async fn time_out(
        &self,
        parent_task_id: &TaskId,
        now_millis: u64,
    ) -> Result<TimeoutOutcome, StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let now = millis(now_millis, "now_millis")?;
        // Compare-and-set on `status` inside the transaction: the parent's status and the
        // persisted deadline are re-read here, so a wake or a child transition that committed
        // first is observed instead of raced (RFC §3.3).
        let parked = sqlx::query_as::<_, (i64, String)>(
            "SELECT w.deadline_millis, t.status FROM parent_waits w
             JOIN tasks t ON t.id = w.parent_task_id WHERE w.parent_task_id = ?",
        )
        .bind(parent_task_id.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_row)?;
        let Some((deadline, status)) = parked else {
            tx.rollback().await.map_err(unavailable)?;
            return Ok(TimeoutOutcome::NotParked);
        };
        if status != TaskStatus::WaitingChildren.as_str() {
            tx.rollback().await.map_err(unavailable)?;
            return Ok(TimeoutOutcome::NotParked);
        }
        if u64::try_from(deadline).unwrap_or(u64::MAX) > now_millis {
            tx.rollback().await.map_err(unavailable)?;
            return Ok(TimeoutOutcome::Pending);
        }
        let moved = sqlx::query(
            "UPDATE tasks SET status = 'needs_human_check', updated_at = ?
             WHERE id = ? AND status = 'waiting_children'",
        )
        .bind(now)
        .bind(parent_task_id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(map_row)?
        .rows_affected();
        if moved != 1 {
            tx.rollback().await.map_err(unavailable)?;
            return Ok(TimeoutOutcome::NotParked);
        }
        // Timeout wins for the parent only: it produces no wake for this batch.
        sqlx::query(
            "INSERT INTO parent_wakes (parent_task_id, parent_attempt_id, woken_at_millis)
             SELECT parent_task_id, parent_attempt_id, ? FROM parent_waits
             WHERE parent_task_id = ?
             ON CONFLICT(parent_task_id, parent_attempt_id) DO NOTHING",
        )
        .bind(now)
        .bind(parent_task_id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(map_row)?;
        let payload = serde_json::json!({
            "reason": "wait_timeout",
            "deadline_millis": deadline,
        })
        .to_string();
        write_event(
            &mut tx,
            parent_task_id,
            "parent_wait_timed_out",
            &payload,
            now,
        )
        .await?;
        write_outbox(
            &mut tx,
            Some(&format!(
                "parent-wait-timed-out-{}",
                parent_task_id.as_str()
            )),
            Some("task.orchestration"),
            &payload,
            now,
        )
        .await?;
        tx.commit().await.map_err(unavailable)?;
        Ok(TimeoutOutcome::TimedOut)
    }

    async fn parked_at_restart(&self) -> Result<Vec<ParentWait>, StorageError> {
        let rows = sqlx::query_as::<_, (String, String, i64)>(
            "SELECT w.parent_task_id, w.parent_attempt_id, w.deadline_millis
             FROM parent_waits w JOIN tasks t ON t.id = w.parent_task_id
             WHERE t.status = 'waiting_children' ORDER BY w.parent_task_id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_row)?;
        rows.into_iter().map(Self::wait_row).collect()
    }
}

/// SQLite standing-authorization adapter.
#[derive(Debug, Clone)]
pub struct SqliteStandingAuthorizationStore {
    pool: SqlitePool,
}

impl SqliteStandingAuthorizationStore {
    /// Builds the adapter over an already-migrated pool.
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl StandingAuthorizationStore for SqliteStandingAuthorizationStore {
    async fn bind(
        &self,
        bundle: StandingAuthorization,
    ) -> Result<AuthorizationOutcome, AuthorizationRefusal> {
        let mut tx = begin_immediate(&self.pool)
            .await
            .map_err(AuthorizationRefusal::Storage)?;
        let now_expiry = millis(bundle.expires_at_millis, "expires_at_millis")
            .map_err(AuthorizationRefusal::Storage)?;
        let current = sqlx::query_as::<_, (String, String, String, i64)>(
            "SELECT principal, harness_id, tool_set, expires_at_millis
             FROM standing_authorizations WHERE task_id = ? AND attempt_id = ? AND revoked_at_millis IS NULL",
        )
        .bind(bundle.task_id.as_str())
        .bind(bundle.attempt_id.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| AuthorizationRefusal::Storage(map_row(error)))?;
        if let Some((principal, harness_id, tool_set, expires_at)) = current {
            if principal != bundle.principal || harness_id != bundle.harness_id {
                tx.rollback()
                    .await
                    .map_err(unavailable)
                    .map_err(AuthorizationRefusal::Storage)?;
                return Err(AuthorizationRefusal::Mismatch);
            }
            let stored: Vec<String> = serde_json::from_str(&tool_set).map_err(|_| {
                AuthorizationRefusal::Storage(StorageError::Corrupt {
                    reason: "stored tool set is not a JSON array".to_string(),
                })
            })?;
            let requested: Vec<String> = serde_json::from_str(&bundle.tool_set).map_err(|_| {
                AuthorizationRefusal::Storage(StorageError::PreconditionFailed {
                    reason: "bundle tool set is not a JSON array".to_string(),
                })
            })?;
            // Bundles only tighten: a wider tool set, a non-read-only purpose coming from a
            // read-only grant, or a longer TTL is refused.
            if !requested.iter().all(|tool| stored.contains(tool)) {
                tx.rollback()
                    .await
                    .map_err(unavailable)
                    .map_err(AuthorizationRefusal::Storage)?;
                return Err(AuthorizationRefusal::Widens { field: "tool_set" });
            }
            // Purposes are a flat set with no ordering (RFC §2.3 item 5): a bundle may keep
            // the stored purpose or narrow `implement` to a read-only one, never widen a
            // read-only grant back to `implement`.
            let stored_purpose = sqlx::query_scalar::<_, String>(
                "SELECT purpose FROM standing_authorizations
                 WHERE task_id = ? AND attempt_id = ? AND revoked_at_millis IS NULL",
            )
            .bind(bundle.task_id.as_str())
            .bind(bundle.attempt_id.as_str())
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| AuthorizationRefusal::Storage(map_row(error)))?;
            let stored_purpose =
                require_purpose(&stored_purpose).map_err(AuthorizationRefusal::Storage)?;
            if stored_purpose.is_read_only() && !bundle.purpose.is_read_only() {
                tx.rollback()
                    .await
                    .map_err(unavailable)
                    .map_err(AuthorizationRefusal::Storage)?;
                return Err(AuthorizationRefusal::Widens { field: "purpose" });
            }
            if now_expiry > expires_at {
                tx.rollback()
                    .await
                    .map_err(unavailable)
                    .map_err(AuthorizationRefusal::Storage)?;
                return Err(AuthorizationRefusal::Widens { field: "ttl" });
            }
            sqlx::query(
                "UPDATE standing_authorizations
                 SET tool_set = ?, purpose = ?, expires_at_millis = ?
                 WHERE task_id = ? AND attempt_id = ? AND principal = ?",
            )
            .bind(&bundle.tool_set)
            .bind(bundle.purpose.as_str())
            .bind(now_expiry)
            .bind(bundle.task_id.as_str())
            .bind(bundle.attempt_id.as_str())
            .bind(&bundle.principal)
            .execute(&mut *tx)
            .await
            .map_err(|error| AuthorizationRefusal::Storage(map_row(error)))?;
            tx.commit()
                .await
                .map_err(unavailable)
                .map_err(AuthorizationRefusal::Storage)?;
            return Ok(AuthorizationOutcome::Bound);
        }
        let inserted = sqlx::query(
            "INSERT INTO standing_authorizations
             (task_id, attempt_id, principal, harness_id, purpose, tool_set, expires_at_millis)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(bundle.task_id.as_str())
        .bind(bundle.attempt_id.as_str())
        .bind(&bundle.principal)
        .bind(&bundle.harness_id)
        .bind(bundle.purpose.as_str())
        .bind(&bundle.tool_set)
        .bind(now_expiry)
        .execute(&mut *tx)
        .await;
        if let Err(error) = inserted {
            tx.rollback()
                .await
                .map_err(unavailable)
                .map_err(AuthorizationRefusal::Storage)?;
            return Err(AuthorizationRefusal::Storage(map_row(error)));
        }
        tx.commit()
            .await
            .map_err(unavailable)
            .map_err(AuthorizationRefusal::Storage)?;
        Ok(AuthorizationOutcome::Created)
    }

    async fn get(
        &self,
        task_id: &TaskId,
        attempt_id: &AttemptId,
    ) -> Result<Option<StandingAuthorization>, StorageError> {
        let row = sqlx::query_as::<
            _,
            (String, String, String, String, String, String, i64),
        >(
            "SELECT task_id, attempt_id, principal, harness_id, purpose, tool_set, expires_at_millis
             FROM standing_authorizations
             WHERE task_id = ? AND attempt_id = ? AND revoked_at_millis IS NULL",
        )
        .bind(task_id.as_str())
        .bind(attempt_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(map_row)?;
        row.map(
            |(task_id, attempt_id, principal, harness_id, purpose, tool_set, expires_at)| {
                Ok(StandingAuthorization {
                    task_id: TaskId::new(task_id),
                    attempt_id: AttemptId::new(attempt_id),
                    principal,
                    harness_id,
                    purpose: require_purpose(&purpose)?,
                    tool_set,
                    expires_at_millis: u64::try_from(expires_at).map_err(|_| {
                        StorageError::Corrupt {
                            reason: "authorization expiry is negative".to_string(),
                        }
                    })?,
                })
            },
        )
        .transpose()
    }

    async fn revoke(
        &self,
        task_id: &TaskId,
        attempt_id: &AttemptId,
        revoked_at_millis: u64,
    ) -> Result<(), StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let now = millis(revoked_at_millis, "revoked_at_millis")?;
        sqlx::query(
            "UPDATE standing_authorizations SET revoked_at_millis = ?
             WHERE task_id = ? AND attempt_id = ? AND revoked_at_millis IS NULL",
        )
        .bind(now)
        .bind(task_id.as_str())
        .bind(attempt_id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(map_row)?;
        tx.commit().await.map_err(unavailable)
    }

    async fn decide(
        &self,
        task_id: &TaskId,
        attempt_id: &AttemptId,
        purpose: Purpose,
        tool: &str,
        write_class: bool,
        now_millis: u64,
    ) -> Result<AuthorizationDecision, StorageError> {
        let grant = self.get(task_id, attempt_id).await?;
        let Some(grant) = grant else {
            return Ok(AuthorizationDecision::Denied {
                reason: "no standing authorization",
            });
        };
        if grant.expires_at_millis <= now_millis {
            return Ok(AuthorizationDecision::Denied {
                reason: "standing authorization expired",
            });
        }
        // Read-only purposes deny every write-class tool at the governance boundary (C-19/C-23).
        if write_class && (grant.purpose.is_read_only() || purpose.is_read_only()) {
            return Ok(AuthorizationDecision::Denied {
                reason: "read-only purpose denies write-class tools",
            });
        }
        let allowed: Vec<String> =
            serde_json::from_str(&grant.tool_set).map_err(|_| StorageError::Corrupt {
                reason: "stored tool set is not a JSON array".to_string(),
            })?;
        if !allowed.iter().any(|name| name == tool) {
            return Ok(AuthorizationDecision::Denied {
                reason: "tool not in the granted tool set",
            });
        }
        // Purposes are a flat set: a read-only grant never covers a non-read-only call.
        if grant.purpose.is_read_only() && !purpose.is_read_only() {
            return Ok(AuthorizationDecision::Denied {
                reason: "purpose mismatch",
            });
        }
        Ok(AuthorizationDecision::Allowed)
    }
}

/// Live process probe: `(pid, process_start) -> alive`, or a fault when the probe itself
/// cannot determine the answer (I/O error, timeout). Faults fail closed as `ProbeFault`.
pub type ProcessProbe = Arc<
    dyn Fn(u32, String) -> Pin<Box<dyn Future<Output = Result<bool, ()>> + Send>> + Send + Sync,
>;

/// SQLite process-stop evidence adapter.
#[derive(Clone)]
pub struct SqliteProcessStopEvidence {
    pool: SqlitePool,
    /// Live probe: `(pid, process_start) -> alive`. Injected so tests never depend on the
    /// host process table; production supplies the real probe.
    probe: ProcessProbe,
}

impl SqliteProcessStopEvidence {
    /// Builds the evidence adapter over an already-migrated pool and a live process probe.
    pub fn new(pool: SqlitePool, probe: ProcessProbe) -> Self {
        Self { pool, probe }
    }
}

impl std::fmt::Debug for SqliteProcessStopEvidence {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("SqliteProcessStopEvidence").finish()
    }
}

async fn worker_evidence_in(
    conn: &mut sqlx::SqliteConnection,
    child_task_id: &TaskId,
) -> Result<Option<ProcessEvidence>, StorageError> {
    let row = sqlx::query_as::<_, (String, i64, String, String, i64)>(
        "SELECT operation_id, pid, process_start, tree_snapshot, recorded_at_millis
         FROM child_processes WHERE child_task_id = ?",
    )
    .bind(child_task_id.as_str())
    .fetch_optional(conn)
    .await
    .map_err(map_row)?;
    row.map(
        |(operation_id, pid, process_start, tree_snapshot, recorded_at_millis)| {
            Ok(ProcessEvidence {
                operation_id: OperationId::new(operation_id),
                pid: u32::try_from(pid).map_err(|_| StorageError::Corrupt {
                    reason: "process id is negative".to_string(),
                })?,
                process_start,
                tree_snapshot,
                recorded_at_millis: u64::try_from(recorded_at_millis).map_err(|_| {
                    StorageError::Corrupt {
                        reason: "recorded_at_millis is negative".to_string(),
                    }
                })?,
            })
        },
    )
    .transpose()
}

#[async_trait]
impl ProcessStopEvidence for SqliteProcessStopEvidence {
    async fn evidence(
        &self,
        child_task_id: &TaskId,
    ) -> Result<Option<ProcessEvidence>, StorageError> {
        let mut conn = self.pool.acquire().await.map_err(unavailable)?;
        worker_evidence_in(&mut conn, child_task_id).await
    }

    async fn is_stopped(&self, child_task_id: &TaskId) -> Result<StopVerdict, StorageError> {
        Ok(self.verdict_reason(child_task_id).await?.verdict())
    }

    async fn verdict_reason(
        &self,
        child_task_id: &TaskId,
    ) -> Result<StopVerdictReason, StorageError> {
        let Some(evidence) = self.evidence(child_task_id).await? else {
            // A caller with a reserved dispatch must separately require spawn evidence.
            return Ok(StopVerdictReason::TreeGone);
        };
        Ok(self.probe_snapshot(&evidence).await)
    }

    async fn probe_snapshot(&self, evidence: &ProcessEvidence) -> StopVerdictReason {
        // A malformed tree or a missing start identity cannot prove a stop.
        let Ok(tree) = serde_json::from_str::<Vec<(u32, String)>>(&evidence.tree_snapshot) else {
            return StopVerdictReason::ProbeFault;
        };
        let root = (evidence.pid, evidence.process_start.clone());
        for (pid, start) in std::iter::once(root).chain(tree) {
            if start.is_empty() {
                return StopVerdictReason::NoIdentity;
            }
            match (self.probe)(pid, start).await {
                Err(()) => return StopVerdictReason::ProbeFault,
                Ok(true) => return StopVerdictReason::TrackedProcessAlive { pid },
                Ok(false) => {}
            }
        }
        StopVerdictReason::TreeGone
    }
}

/// Production process probe for local workers (C-18, Linux).
///
/// Liveness is `kill(pid, 0)` through `rustix` (an allowed dependency); the process start time
/// is field 22 of `/proc/<pid>/stat` (clock ticks since boot), read with plain `std`. A PID
/// that is alive but was started at a different tick than recorded was reused by an unrelated
/// process and does not count as the worker.
///
/// Windows: no allowed dependency exposes process creation time, so this probe reports every
/// alive PID as `alive` (the conservative verdict: never claims a stop it cannot prove). The
/// PID-reuse discrimination is therefore Linux-only until a Windows source is approved.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalProcessProbe;

impl LocalProcessProbe {
    /// Builds a boxed probe suitable for [`SqliteProcessStopEvidence::new`].
    pub fn boxed() -> ProcessProbe {
        Arc::new(|pid: u32, start: String| Box::pin(async move { Ok(!Self::is_gone(pid, &start)) }))
    }

    /// Whether the recorded `(pid, start)` pair is confirmed gone.
    ///
    /// Faults never come from this probe: a PID that cannot be examined counts as alive,
    /// so the verdict is `Alive` rather than `ProbeFault`.
    pub fn is_gone(pid: u32, recorded_start: &str) -> bool {
        if !process_is_running(pid) {
            return true;
        }
        #[cfg(target_os = "linux")]
        {
            // A live process whose start time differs from the recorded one is a reused
            // PID: the worker itself is gone. An unreadable stat is not proof of anything.
            match process_start(pid) {
                Some(start) => start != recorded_start,
                None => false,
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            // No allowed dependency exposes process creation time here, so a reused PID
            // cannot be told apart: the conservative verdict keeps the worker alive.
            let _ = recorded_start;
            false
        }
    }
}

/// `kill(pid, 0)`: ESRCH means no such process; success or EPERM means it exists.
#[cfg(unix)]
fn process_is_running(pid: u32) -> bool {
    let raw = i32::try_from(pid).unwrap_or(i32::MAX);
    let Some(pid) = rustix::process::Pid::from_raw(raw) else {
        return false;
    };
    !matches!(
        rustix::process::test_kill_process(pid),
        Err(rustix::io::Errno::SRCH)
    )
}

/// `tasklist` is the only std-only Windows way to ask about another process. Fail-closed: a
/// failed query keeps the process alive (never claims a stop it cannot prove).
#[cfg(windows)]
fn process_is_running(pid: u32) -> bool {
    let Some(system_root) = std::env::var_os("SystemRoot") else {
        return true;
    };
    let mut command = std::process::Command::new(
        std::path::PathBuf::from(system_root)
            .join("System32")
            .join("tasklist.exe"),
    );
    command
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .env_clear();
    for name in [
        "SystemRoot",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "TEMP",
        "TMP",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    match command.output() {
        Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.split(',').nth(1))
            .any(|field| field.trim_matches('"') == pid.to_string()),
        _ => true,
    }
}

/// Reads the start time of the current process in the probe's format, for adapters that record
/// evidence at spawn. Returns `None` when the platform cannot provide it.
#[allow(unused_variables)]
pub fn process_start(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (_, rest) = stat.rsplit_once(')')?;
        rest.split_whitespace().nth(19).map(str::to_string)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// SQLite record of child worktree allocations (migration `0018`).
#[derive(Debug, Clone)]
pub struct SqliteWorktreeRecordStore {
    pool: SqlitePool,
}

impl SqliteWorktreeRecordStore {
    /// Builds the adapter over an already-migrated pool.
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl WorktreeRecordStore for SqliteWorktreeRecordStore {
    async fn get(&self, child_task_id: &TaskId) -> Result<Option<WorktreeRecord>, StorageError> {
        let row = sqlx::query_as::<_, (String, String)>(
            "SELECT path, branch FROM child_worktrees WHERE child_task_id = ?",
        )
        .bind(child_task_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(map_row)?;
        Ok(row.map(|(path, branch)| WorktreeRecord { path, branch }))
    }

    async fn insert(
        &self,
        child_task_id: &TaskId,
        record: WorktreeRecord,
        base_commit: &str,
        timestamp_millis: u64,
    ) -> Result<(), StorageError> {
        let now = millis(timestamp_millis, "timestamp_millis")?;
        sqlx::query(
            "INSERT INTO child_worktrees
             (child_task_id, path, branch, base_commit, created_at_millis)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(child_task_id.as_str())
        .bind(&record.path)
        .bind(&record.branch)
        .bind(base_commit)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(map_row)?;
        Ok(())
    }

    async fn delete(&self, child_task_id: &TaskId) -> Result<(), StorageError> {
        sqlx::query("DELETE FROM child_worktrees WHERE child_task_id = ?")
            .bind(child_task_id.as_str())
            .execute(&self.pool)
            .await
            .map_err(map_row)?;
        Ok(())
    }
}

/// SQLite review snapshot store (migration `0019`).
#[derive(Clone)]
pub struct SqliteReviewSnapshotRepository {
    pool: SqlitePool,
    now: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl std::fmt::Debug for SqliteReviewSnapshotRepository {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SqliteReviewSnapshotRepository")
            .finish_non_exhaustive()
    }
}

impl SqliteReviewSnapshotRepository {
    /// Builds the adapter over an already-migrated pool, stamping rows with `now`.
    pub fn new(pool: SqlitePool, now: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        Self { pool, now }
    }
}

#[async_trait]
impl ReviewSnapshotRepository for SqliteReviewSnapshotRepository {
    async fn create(&self, snapshot: ReviewSnapshot) -> Result<(), StorageError> {
        let now = millis((self.now)(), "clock")?;
        sqlx::query(
            "INSERT INTO review_snapshots
             (snapshot_id, task_id, commit_sha, diff_digest, base_commit, worktree_path,
              implementer_vendor, created_at_millis)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&snapshot.snapshot_id)
        .bind(snapshot.task_id.as_str())
        .bind(&snapshot.commit_sha)
        .bind(&snapshot.diff_digest)
        .bind(&snapshot.base_commit)
        .bind(&snapshot.worktree_path)
        .bind(&snapshot.implementer_vendor)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(map_row)?;
        Ok(())
    }

    async fn get(&self, snapshot_id: &str) -> Result<Option<ReviewSnapshot>, StorageError> {
        sqlx::query_as::<_, SnapshotRow>(
            "SELECT snapshot_id, task_id, commit_sha, diff_digest, base_commit, worktree_path,
                    implementer_vendor
             FROM review_snapshots WHERE snapshot_id = ?",
        )
        .bind(snapshot_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_row)?
        .map(snapshot_row)
        .transpose()
    }

    async fn latest_of_task(
        &self,
        task_id: &TaskId,
    ) -> Result<Option<ReviewSnapshot>, StorageError> {
        sqlx::query_as::<_, SnapshotRow>(
            "SELECT snapshot_id, task_id, commit_sha, diff_digest, base_commit, worktree_path,
                    implementer_vendor
             FROM review_snapshots WHERE task_id = ?
             ORDER BY created_at_millis DESC, snapshot_id DESC LIMIT 1",
        )
        .bind(task_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(map_row)?
        .map(snapshot_row)
        .transpose()
    }

    async fn bind(&self, result: ReviewResult) -> Result<(), ReviewRefusal> {
        let mut tx = begin_immediate(&self.pool).await?;
        let Some(snapshot) = sqlx::query_as::<_, (String, String)>(
            "SELECT commit_sha, diff_digest FROM review_snapshots WHERE snapshot_id = ?",
        )
        .bind(&result.snapshot_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| ReviewRefusal::Storage(map_row(error)))?
        else {
            tx.rollback().await.map_err(unavailable)?;
            return Err(ReviewRefusal::UnknownSnapshot(result.snapshot_id));
        };
        let taken = sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM review_results WHERE snapshot_id = ?)",
        )
        .bind(&result.snapshot_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| ReviewRefusal::Storage(map_row(error)))?;
        if taken == 1 {
            tx.rollback().await.map_err(unavailable)?;
            return Err(ReviewRefusal::AlreadyReviewed(result.snapshot_id));
        }
        if snapshot != (result.commit_sha.clone(), result.diff_digest.clone()) {
            tx.rollback().await.map_err(unavailable)?;
            return Err(ReviewRefusal::StaleResult {
                snapshot_id: result.snapshot_id,
            });
        }
        let now = millis((self.now)(), "clock")?;
        sqlx::query(
            "INSERT INTO review_results
             (snapshot_id, commit_sha, diff_digest, reviewer_engine_id, reviewer_vendor,
              accepted, vendor_release_by, created_at_millis)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&result.snapshot_id)
        .bind(&result.commit_sha)
        .bind(&result.diff_digest)
        .bind(&result.reviewer_engine_id)
        .bind(&result.reviewer_vendor)
        .bind(result.accepted)
        .bind(&result.vendor_release_by)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|error| ReviewRefusal::Storage(map_row(error)))?;
        tx.commit().await.map_err(unavailable)?;
        Ok(())
    }

    async fn result_of(&self, snapshot_id: &str) -> Result<Option<ReviewResult>, StorageError> {
        let row =
            sqlx::query_as::<_, (String, String, String, Option<String>, bool, Option<String>)>(
                "SELECT commit_sha, diff_digest, reviewer_engine_id, reviewer_vendor, accepted,
                    vendor_release_by
             FROM review_results WHERE snapshot_id = ?",
            )
            .bind(snapshot_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_row)?;
        row.map(
            |(
                commit_sha,
                diff_digest,
                reviewer_engine_id,
                reviewer_vendor,
                accepted,
                vendor_release_by,
            )| {
                Ok(ReviewResult {
                    snapshot_id: snapshot_id.to_string(),
                    commit_sha,
                    diff_digest,
                    reviewer_engine_id,
                    reviewer_vendor,
                    accepted,
                    vendor_release_by,
                })
            },
        )
        .transpose()
    }
}

type SnapshotRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
);

fn snapshot_row(
    (snapshot_id, task_id, commit_sha, diff_digest, base_commit, worktree_path, implementer_vendor): SnapshotRow,
) -> Result<ReviewSnapshot, StorageError> {
    Ok(ReviewSnapshot {
        snapshot_id,
        task_id: TaskId::new(task_id),
        commit_sha,
        diff_digest,
        base_commit,
        worktree_path,
        implementer_vendor,
    })
}

/// SQLite worktree baseline store (migration `0020`).
#[derive(Clone)]
pub struct SqliteWorktreeBaselineRepository {
    pool: SqlitePool,
}

impl std::fmt::Debug for SqliteWorktreeBaselineRepository {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SqliteWorktreeBaselineRepository")
            .finish_non_exhaustive()
    }
}

impl SqliteWorktreeBaselineRepository {
    /// Builds the adapter over an already-migrated pool.
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl WorktreeBaselineRepository for SqliteWorktreeBaselineRepository {
    async fn get(&self, task_id: &TaskId) -> Result<Option<WorktreeBaseline>, StorageError> {
        let row = sqlx::query_as::<_, (String, String, i64)>(
            "SELECT head, state_hash, operation_count FROM worktree_baselines WHERE task_id = ?",
        )
        .bind(task_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(map_row)?;
        row.map(|(head, state_hash, operation_count)| {
            u64::try_from(operation_count)
                .map(|operation_count| WorktreeBaseline {
                    task_id: task_id.clone(),
                    head,
                    state_hash,
                    operation_count,
                })
                .map_err(|_| StorageError::Corrupt {
                    reason: "operation_count is negative".to_string(),
                })
        })
        .transpose()
    }

    async fn put(
        &self,
        baseline: WorktreeBaseline,
        timestamp_millis: u64,
    ) -> Result<(), StorageError> {
        let now = millis(timestamp_millis, "timestamp_millis")?;
        let count = i64::try_from(baseline.operation_count).map_err(|_| {
            StorageError::PreconditionFailed {
                reason: "operation_count exceeds the SQLite integer range".to_string(),
            }
        })?;
        sqlx::query(
            "INSERT INTO worktree_baselines (task_id, head, state_hash, operation_count, recorded_at_millis)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(task_id) DO UPDATE SET
                head = excluded.head,
                state_hash = excluded.state_hash,
                operation_count = excluded.operation_count,
                recorded_at_millis = excluded.recorded_at_millis",
        )
        .bind(baseline.task_id.as_str())
        .bind(&baseline.head)
        .bind(&baseline.state_hash)
        .bind(count)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(map_row)?;
        Ok(())
    }

    async fn operation_count(&self, task_id: &TaskId) -> Result<u64, StorageError> {
        let count =
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM operations WHERE task_id = ?")
                .bind(task_id.as_str())
                .fetch_one(&self.pool)
                .await
                .map_err(map_row)?;
        u64::try_from(count).map_err(|_| StorageError::Corrupt {
            reason: "operation count is negative".to_string(),
        })
    }
}

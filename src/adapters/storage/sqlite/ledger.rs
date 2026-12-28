// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! SQLite implementations of the task ledger, operations ledger, outbox and startup
//! reconciliation. Every write path uses `BEGIN IMMEDIATE` and keeps all related records in
//! one transaction; transaction handles never escape this module.

use sqlx::SqlitePool;

use crate::contracts::errors::StorageError;
use crate::contracts::models::{AttemptId, OperationId, TaskId, TaskStatus};
use crate::contracts::ports::{
    CancellationDispatch, CommittedTaskTransition, CreateTaskRequest, OperationCompletion,
    OperationExecutionRequest, OperationOutcome, OperationRecord, OperationRepository,
    OutboxMessage, OutboxRepository, ReconciliationReport, StartupReconciliation, StoredTaskEvent,
    TICKET_TTL_MILLIS, TaskRecord, TaskRepository, TaskTransition, TaskTransitionOutcome,
    ToolOperationFinish, ToolOperationLedger, ToolOperationStart,
};
use crate::domain::task_fsm::{allows_cancel_suspension, is_allowed};

use super::{begin_immediate, busy_as_conflict};

// Keep the read queries and their plan tests inside the ledger's privacy boundary.
#[path = "task_reads.rs"]
mod task_reads;

fn unavailable(error: impl std::fmt::Display) -> StorageError {
    StorageError::Unavailable {
        reason: error.to_string(),
    }
}

pub(super) fn map_row(error: sqlx::Error) -> StorageError {
    match error {
        sqlx::Error::RowNotFound => StorageError::NotFound {
            entity: "row".to_string(),
            id: String::new(),
        },
        sqlx::Error::Database(ref database_error) if database_error.is_unique_violation() => {
            StorageError::Conflict {
                resource: "ledger unique constraint".to_string(),
            }
        }
        _ => busy_as_conflict(error),
    }
}

async fn insert_task_if_missing(
    tx: &mut sqlx::SqliteConnection,
    task_id: &TaskId,
    status: &str,
    now: i64,
) -> Result<(), StorageError> {
    sqlx::query(
        "INSERT OR IGNORE INTO tasks (id, status, updated_at, created_at) \
         VALUES (?, ?, ?, ?)",
    )
    .bind(task_id.as_str())
    .bind(status)
    .bind(now)
    .bind(now)
    .execute(tx)
    .await
    .map_err(map_row)?;
    Ok(())
}

async fn next_event_seq(
    tx: &mut sqlx::SqliteConnection,
    task_id: &TaskId,
) -> Result<i64, StorageError> {
    sqlx::query_scalar::<_, i64>(
        "SELECT COALESCE(MAX(seq), 0) + 1 FROM task_events WHERE task_id = ?",
    )
    .bind(task_id.as_str())
    .fetch_one(&mut *tx)
    .await
    .map_err(map_row)
}

pub(super) async fn write_event(
    tx: &mut sqlx::SqliteConnection,
    task_id: &TaskId,
    kind: &str,
    payload: &str,
    now: i64,
) -> Result<i64, StorageError> {
    let seq = next_event_seq(tx, task_id).await?;
    sqlx::query(
        "INSERT INTO task_events (task_id, seq, kind, payload, created_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(task_id.as_str())
    .bind(seq)
    .bind(kind)
    .bind(payload)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(map_row)?;
    Ok(seq)
}

pub(super) async fn write_outbox(
    tx: &mut sqlx::SqliteConnection,
    event_id: Option<&str>,
    topic: Option<&str>,
    payload: &str,
    now: i64,
) -> Result<(), StorageError> {
    if let (Some(event_id), Some(topic)) = (event_id, topic) {
        sqlx::query(
            "INSERT INTO outbox (event_id, topic, payload, created_at) VALUES (?, ?, ?, ?)",
        )
        .bind(event_id)
        .bind(topic)
        .bind(payload)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(map_row)?;
    }
    Ok(())
}

/// SQLite task ledger: one atomic state change plus event plus outbox record.
#[derive(Debug, Clone)]
pub struct SqliteTaskLedger {
    pool: SqlitePool,
}

enum TransitionContext {
    Ordinary,
    Timeout(u64),
    Cancellation(Option<CancellationDispatch>),
}

impl SqliteTaskLedger {
    /// Builds the adapter over an already-migrated pool.
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    // Timeouts use the ordinary FSM and atomic ledger writes. Recheck the
    // observation before reporting either operation guard for the current row.
    async fn transition(
        &self,
        mut transition: TaskTransition,
        context: TransitionContext,
    ) -> Result<TaskTransitionOutcome, StorageError> {
        let timeout_observation = match &context {
            TransitionContext::Timeout(observed) => Some(*observed),
            _ => None,
        };
        let dispatch = match &context {
            TransitionContext::Cancellation(dispatch) => dispatch.as_ref(),
            _ => None,
        };
        let mut tx = begin_immediate(&self.pool).await?;
        let timestamp_millis = i64::try_from(transition.timestamp_millis).map_err(|_| {
            StorageError::PreconditionFailed {
                reason: "transition timestamp_millis exceeds the SQLite integer range".to_string(),
            }
        })?;
        let stored_status = if let Some(observed) = timeout_observation {
            // BEGIN IMMEDIATE fences this read through the state and ledger writes.
            // A task may have left Running and re-entered it since page selection.
            let status = sqlx::query_scalar::<_, String>(
                "SELECT status FROM tasks WHERE id = ? AND updated_at = ?",
            )
            .bind(transition.task_id.as_str())
            .bind(
                i64::try_from(observed).map_err(|_| StorageError::PreconditionFailed {
                    reason: "observed task time exceeds the SQLite integer range".into(),
                })?,
            )
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_row)?;
            let Some(status) = status else {
                tx.rollback().await.map_err(unavailable)?;
                return Ok(TaskTransitionOutcome::Stale);
            };
            status
        } else {
            if matches!(&context, TransitionContext::Ordinary) {
                insert_task_if_missing(
                    &mut tx,
                    &transition.task_id,
                    transition.from.as_str(),
                    timestamp_millis,
                )
                .await?;
            }
            sqlx::query_scalar::<_, String>("SELECT status FROM tasks WHERE id = ?")
                .bind(transition.task_id.as_str())
                .fetch_one(&mut *tx)
                .await
                .map_err(map_row)?
        };
        let stored_status =
            TaskStatus::parse(&stored_status).ok_or_else(|| StorageError::Corrupt {
                reason: format!(
                    "task {} has an unrecognized status {}",
                    transition.task_id, stored_status
                ),
            })?;
        if timeout_observation.is_some() && stored_status != transition.from {
            tx.rollback().await.map_err(unavailable)?;
            return Ok(TaskTransitionOutcome::Stale);
        }
        let cancelling = matches!(context, TransitionContext::Cancellation(_));
        // A wake can commit even after the orchestrator's final read. It ends the wait
        // without starting a new attempt. Reconcile only that race under the write lock.
        if cancelling
            && transition.from == TaskStatus::WaitingChildren
            && stored_status == TaskStatus::Queued
        {
            transition.from = stored_status;
        }
        let allowed = if cancelling && transition.to == TaskStatus::NeedsHumanCheck {
            let suspended_child = stored_status == TaskStatus::Queued
                && sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM subtasks s JOIN tasks t ON t.id = s.task_id
                     WHERE s.parent_task_id = ? AND t.status = 'needs_human_check')",
                )
                .bind(transition.task_id.as_str())
                .fetch_one(&mut *tx)
                .await
                .map_err(map_row)?;
            allows_cancel_suspension(stored_status, suspended_child)
        } else {
            is_allowed(stored_status, transition.to)
        };
        if !allowed {
            tx.rollback().await.map_err(unavailable)?;
            return Err(StorageError::PreconditionFailed {
                reason: format!(
                    "task {} cannot transition from {} to {}",
                    transition.task_id, stored_status, transition.to
                ),
            });
        }
        if stored_status != transition.from {
            tx.rollback().await.map_err(unavailable)?;
            return Err(StorageError::Conflict {
                resource: format!(
                    "task {} transition from {}",
                    transition.task_id, transition.from
                ),
            });
        }
        // Recheck under the write lock in case a child appeared during the stop cascade.
        if transition.to == TaskStatus::Cancelled
            && super::orchestration::has_pending_descendants(&mut tx, &transition.task_id).await?
        {
            tx.rollback().await.map_err(unavailable)?;
            return Err(StorageError::Conflict {
                resource: format!("task {} has unfinished descendants", transition.task_id),
            });
        }
        if transition.to != TaskStatus::NeedsHumanCheck {
            let unreviewed = sqlx::query_scalar::<_, i64>(
                "SELECT EXISTS(SELECT 1 FROM operations WHERE task_id = ? \
                 AND status = 'Unknown' AND review_status = 'Unreviewed')",
            )
            .bind(transition.task_id.as_str())
            .fetch_one(&mut *tx)
            .await
            .map_err(map_row)?;
            if unreviewed == 1 {
                tx.rollback().await.map_err(unavailable)?;
                if timeout_observation.is_some() {
                    return Ok(TaskTransitionOutcome::BlockedByUnreviewedUnknown);
                }
                return Err(StorageError::PreconditionFailed {
                    reason: format!(
                        "task {} has an unreviewed Unknown operation and may move only to NeedsHumanCheck",
                        transition.task_id
                    ),
                });
            }
        }
        if stored_status == TaskStatus::NeedsHumanCheck && transition.to == TaskStatus::Queued {
            let not_confirmed_success = sqlx::query_scalar::<_, i64>(
                "SELECT EXISTS(SELECT 1 FROM operations WHERE task_id = ? \
                 AND status = 'Unknown' AND review_status != 'ConfirmedSuccess')",
            )
            .bind(transition.task_id.as_str())
            .fetch_one(&mut *tx)
            .await
            .map_err(map_row)?;
            if not_confirmed_success == 1 {
                tx.rollback().await.map_err(unavailable)?;
                return Err(StorageError::PreconditionFailed {
                    reason: format!(
                        "task {} cannot return to Queued without a ConfirmedSuccess review",
                        transition.task_id
                    ),
                });
            }
        }
        if transition.to.is_terminal() {
            let executing = sqlx::query_scalar::<_, i64>(
                "SELECT EXISTS(SELECT 1 FROM operations WHERE task_id = ? AND status = 'Executing')",
            )
            .bind(transition.task_id.as_str())
            .fetch_one(&mut *tx)
            .await
            .map_err(map_row)?;
            if executing == 1 {
                tx.rollback().await.map_err(unavailable)?;
                if timeout_observation.is_some() {
                    return Ok(TaskTransitionOutcome::BlockedByExecuting);
                }
                return Err(StorageError::PreconditionFailed {
                    reason: format!(
                        "task {} has an Executing operation and cannot reach a terminal status",
                        transition.task_id
                    ),
                });
            }
        }
        if cancelling
            && !super::orchestration::cancellation_matches_in(
                &mut tx,
                &transition.task_id,
                dispatch,
                transition.to,
            )
            .await?
        {
            tx.rollback().await.map_err(unavailable)?;
            return Err(StorageError::Conflict {
                resource: format!("dispatch for task {}", transition.task_id),
            });
        }
        let moved =
            sqlx::query("UPDATE tasks SET status = ?, updated_at = ? WHERE id = ? AND status = ?")
                .bind(transition.to.as_str())
                .bind(timestamp_millis)
                .bind(transition.task_id.as_str())
                .bind(transition.from.as_str())
                .execute(&mut *tx)
                .await
                .map_err(map_row)?
                .rows_affected();
        if moved != 1 {
            tx.rollback().await.map_err(unavailable)?;
            return Err(StorageError::Conflict {
                resource: format!(
                    "task {} transition from {}",
                    transition.task_id, transition.from
                ),
            });
        }
        let event_seq = write_event(
            &mut tx,
            &transition.task_id,
            &transition.event_kind,
            &transition.event_payload,
            timestamp_millis,
        )
        .await?;
        write_outbox(
            &mut tx,
            Some(&transition.outbox_event_id),
            Some(&transition.outbox_topic),
            &transition.event_payload,
            timestamp_millis,
        )
        .await?;
        // The dispatch finishes under the same write lock as the Task transition, after every
        // Task guard has passed. A fenced-out dispatch rolls the Task back with it, so the
        // Task is never terminal while its Attempt is open.
        if transition.to == TaskStatus::Cancelled
            && let Some(dispatch) = dispatch
        {
            let completed = super::orchestration::SqliteSubTaskRepository::complete_dispatch_in(
                &mut tx,
                &dispatch.operation_id,
                dispatch.fencing_token,
                OperationOutcome::Cancelled,
                timestamp_millis as u64,
                true,
            )
            .await?;
            if completed != crate::contracts::orchestration::FencedWrite::Committed {
                tx.rollback().await.map_err(unavailable)?;
                return Err(StorageError::Conflict {
                    resource: format!(
                        "dispatch {} of cancelled task {} was fenced out",
                        dispatch.operation_id, transition.task_id
                    ),
                });
            }
        }
        tx.commit().await.map_err(unavailable)?;
        Ok(TaskTransitionOutcome::Committed(CommittedTaskTransition {
            event_seq: event_seq as u64,
        }))
    }

    async fn commit(
        &self,
        transition: TaskTransition,
        context: TransitionContext,
    ) -> Result<CommittedTaskTransition, StorageError> {
        match self.transition(transition, context).await? {
            TaskTransitionOutcome::Committed(committed) => Ok(committed),
            _ => Err(StorageError::Corrupt {
                reason: "unconditional task transition produced no result".into(),
            }),
        }
    }
}

#[async_trait::async_trait]
impl TaskRepository for SqliteTaskLedger {
    async fn commit_transition(
        &self,
        transition: TaskTransition,
    ) -> Result<CommittedTaskTransition, StorageError> {
        self.commit(transition, TransitionContext::Ordinary).await
    }

    async fn commit_cancellation(
        &self,
        transition: TaskTransition,
        dispatch: Option<CancellationDispatch>,
    ) -> Result<CommittedTaskTransition, StorageError> {
        if !matches!(
            transition.to,
            TaskStatus::Cancelled | TaskStatus::NeedsHumanCheck
        ) {
            return Err(StorageError::PreconditionFailed {
                reason: "invalid cancellation outcome".into(),
            });
        }
        self.commit(transition, TransitionContext::Cancellation(dispatch))
            .await
    }

    async fn create(&self, task: CreateTaskRequest) -> Result<TaskRecord, StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let created_at_millis = i64::try_from(task.created_at_millis).map_err(|_| {
            StorageError::PreconditionFailed {
                reason: "created_at_millis exceeds the SQLite integer range".to_string(),
            }
        })?;
        let inserted = sqlx::query(
            "INSERT INTO tasks (id, status, updated_at, created_at) VALUES (?, ?, ?, ?)",
        )
        .bind(task.task_id.as_str())
        .bind(task.status.as_str())
        .bind(created_at_millis)
        .bind(created_at_millis)
        .execute(&mut *tx)
        .await
        .map_err(map_row)?;
        if inserted.rows_affected() != 1 {
            tx.rollback().await.map_err(unavailable)?;
            return Err(StorageError::Conflict {
                resource: format!("task {}", task.task_id),
            });
        }
        tx.commit().await.map_err(unavailable)?;
        Ok(TaskRecord {
            task_id: task.task_id,
            status: task.status,
            created_at_millis: task.created_at_millis,
            updated_at_millis: task.created_at_millis,
        })
    }

    async fn get(&self, task_id: &TaskId) -> Result<TaskRecord, StorageError> {
        let row = sqlx::query_as::<_, (String, String, i64, i64)>(
            "SELECT id, status, created_at, updated_at FROM tasks WHERE id = ?",
        )
        .bind(task_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(map_row)?;
        match row {
            Some(row) => task_record(row),
            None => Err(not_found(task_id)),
        }
    }

    async fn list(&self) -> Result<Vec<TaskRecord>, StorageError> {
        let rows = sqlx::query_as::<_, (String, String, i64, i64)>(
            "SELECT id, status, created_at, updated_at FROM tasks \
             ORDER BY created_at ASC, id ASC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_row)?;
        rows.into_iter().map(task_record).collect()
    }

    async fn latest_event(
        &self,
        task_id: &TaskId,
    ) -> Result<Option<StoredTaskEvent>, StorageError> {
        let event = sqlx::query_as::<_, (i64, String, String)>(
            "SELECT seq, kind, payload FROM task_events WHERE task_id = ? \
             ORDER BY seq DESC LIMIT 1",
        )
        .bind(task_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(map_row)?;
        Ok(event.map(|(seq, kind, payload)| StoredTaskEvent {
            seq: u64::try_from(seq).unwrap_or(u64::MAX),
            kind,
            payload,
        }))
    }

    async fn events(&self, task_id: &TaskId) -> Result<Vec<StoredTaskEvent>, StorageError> {
        let events = sqlx::query_as::<_, (i64, String, String)>(
            "SELECT seq, kind, payload FROM task_events WHERE task_id = ? ORDER BY seq",
        )
        .bind(task_id.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(map_row)?;
        Ok(events
            .into_iter()
            .map(|(seq, kind, payload)| StoredTaskEvent {
                seq: u64::try_from(seq).unwrap_or(u64::MAX),
                kind,
                payload,
            })
            .collect())
    }

    async fn attempt_session(
        &self,
        task_id: &TaskId,
        attempt_id: &AttemptId,
    ) -> Result<Option<String>, StorageError> {
        sqlx::query_scalar::<_, String>(
            "SELECT session_id FROM attempts WHERE id = ? AND task_id = ?",
        )
        .bind(attempt_id.as_str())
        .bind(task_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(map_row)
    }
}

fn task_record(
    (id, status, created_at, updated_at): (String, String, i64, i64),
) -> Result<TaskRecord, StorageError> {
    // Match task_summary.sql without applying new-request syntax to legacy IDs.
    if id.is_empty() || !id.bytes().all(|byte| (b' '..=b'~').contains(&byte)) {
        return Err(StorageError::Corrupt {
            reason: "task identifier is empty or contains non-printable or non-ASCII data".into(),
        });
    }
    let status = TaskStatus::parse(&status).ok_or_else(|| StorageError::Corrupt {
        reason: "task has an unknown status".to_string(),
    })?;
    let invalid_time = |_| StorageError::Corrupt {
        reason: "task has a negative timestamp".to_string(),
    };
    Ok(TaskRecord {
        task_id: TaskId::new(id),
        status,
        created_at_millis: u64::try_from(created_at).map_err(invalid_time)?,
        updated_at_millis: u64::try_from(updated_at).map_err(invalid_time)?,
    })
}

fn not_found(task_id: &TaskId) -> StorageError {
    StorageError::NotFound {
        entity: "task".to_string(),
        id: task_id.to_string(),
    }
}

/// SQLite operations ledger implementing the fused external-call transaction.
#[derive(Debug, Clone)]
pub struct SqliteOperationLedger {
    pool: SqlitePool,
}

impl SqliteOperationLedger {
    /// Builds the adapter over an already-migrated pool.
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

#[async_trait::async_trait]
impl OperationRepository for SqliteOperationLedger {
    async fn create(
        &self,
        operation: OperationRecord,
        idempotency_key: String,
    ) -> Result<(), StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        insert_task_if_missing(
            &mut tx,
            &operation.task_id,
            "running",
            operation.created_at_millis as i64,
        )
        .await?;
        let inserted = sqlx::query(
            "INSERT INTO operations
             (id, task_id, attempt_id, status, args_hash, tool_name, idempotency_key, created_at)
             VALUES (?, ?, ?, 'Pending', ?, ?, ?, ?)",
        )
        .bind(operation.operation_id.as_str())
        .bind(operation.task_id.as_str())
        .bind(operation.attempt_id.as_str())
        .bind(operation.args_hash.as_str())
        .bind(operation.tool_name.as_str())
        .bind(&idempotency_key)
        .bind(operation.created_at_millis as i64)
        .execute(&mut *tx)
        .await;
        if let Err(error) = inserted {
            tx.rollback().await.map_err(unavailable)?;
            return Err(map_row(error));
        }
        tx.commit().await.map_err(unavailable)
    }

    async fn claim(&self, operation_id: &OperationId) -> Result<(), StorageError> {
        let claimed = sqlx::query(
            "UPDATE operations
             SET status = 'Executing', claimed_at = ?, completed_at = NULL
             WHERE id = ? AND status = 'Pending'",
        )
        .bind(0_i64)
        .bind(operation_id.as_str())
        .execute(&self.pool)
        .await
        .map_err(map_row)?
        .rows_affected();
        if claimed != 1 {
            return Err(StorageError::PreconditionFailed {
                reason: format!("operation {operation_id} is not Pending"),
            });
        }
        Ok(())
    }

    async fn complete(
        &self,
        operation_id: &OperationId,
        result_json: String,
        completed_at_millis: u64,
    ) -> Result<(), StorageError> {
        let completed = sqlx::query(
            "UPDATE operations
             SET status = 'Succeeded', result = ?, completed_at = ?
             WHERE id = ? AND status = 'Executing'",
        )
        .bind(result_json)
        .bind(completed_at_millis as i64)
        .bind(operation_id.as_str())
        .execute(&self.pool)
        .await
        .map_err(map_row)?
        .rows_affected();
        if completed != 1 {
            return Err(StorageError::PreconditionFailed {
                reason: format!("operation {operation_id} is not Executing"),
            });
        }
        Ok(())
    }

    async fn find_by_idempotency_key(
        &self,
        idempotency_key: &str,
    ) -> Result<Option<OperationRecord>, StorageError> {
        let row = sqlx::query_as::<
            _,
            (
                String,
                String,
                String,
                String,
                String,
                Option<String>,
                Option<i64>,
            ),
        >(
            "SELECT id, task_id, attempt_id, status, args_hash, result, completed_at
             FROM operations
             WHERE idempotency_key = ?",
        )
        .bind(idempotency_key)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_row)?;
        Ok(row.map(
            |(id, task_id, attempt_id, status, args_hash, result, completed_at)| OperationRecord {
                operation_id: OperationId::new(id),
                task_id: TaskId::new(task_id),
                attempt_id: AttemptId::new(attempt_id),
                tool_name: String::new(),
                args_hash,
                status,
                result_json: result,
                created_at_millis: 0,
                claimed_at_millis: None,
                completed_at_millis: completed_at.map(|value| value as u64),
            },
        ))
    }

    async fn begin_execution(
        &self,
        request: OperationExecutionRequest,
    ) -> Result<(), StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let now = request.timestamp_millis as i64;
        let running = sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ? AND status = 'running')",
        )
        .bind(request.operation.task_id.as_str())
        .fetch_one(&mut *tx)
        .await
        .map_err(map_row)?;
        if running != 1 {
            tx.rollback().await.map_err(unavailable)?;
            return Err(StorageError::PreconditionFailed {
                reason: format!("task {} is not Running", request.operation.task_id),
            });
        }
        let operation = &request.operation;
        let ticket_id = request.ticket_id.as_str();
        let approval_id = request.approval_id.as_str();
        let network = i64::from(request.allow_network);
        // An empty binding field can never name an exact call.
        if ticket_id.is_empty()
            || operation.task_id.as_str().is_empty()
            || operation.attempt_id.as_str().is_empty()
            || approval_id.is_empty()
            || operation.operation_id.as_str().is_empty()
            || request.session_id.is_empty()
            || operation.tool_name.is_empty()
            || operation.args_hash.is_empty()
            || request.workdir.is_empty()
            || request.snapshot_hash.is_empty()
        {
            tx.rollback().await.map_err(unavailable)?;
            return Err(StorageError::PreconditionFailed {
                reason: format!(
                    "execution request for ticket {ticket_id} has an empty binding field"
                ),
            });
        }
        // The persisted approval is the source of truth for what was approved.
        let approval = sqlx::query_as::<_, (String, String, String, String)>(
            "SELECT task_id, attempt_id, status, snapshot_hash FROM approvals WHERE id = ?",
        )
        .bind(approval_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_row)?;
        let Some((approval_task, approval_attempt, approval_status, approval_snapshot)) = approval
        else {
            tx.rollback().await.map_err(unavailable)?;
            return Err(StorageError::NotFound {
                entity: "approval".to_string(),
                id: approval_id.to_string(),
            });
        };
        let approval_problem = if approval_status != "approved" {
            Some(format!(
                "approval {approval_id} is {approval_status}, not approved"
            ))
        } else if approval_task != operation.task_id.as_str()
            || approval_attempt != operation.attempt_id.as_str()
        {
            Some(format!(
                "approval {approval_id} does not belong to task {} attempt {}",
                operation.task_id, operation.attempt_id
            ))
        } else if approval_snapshot != request.snapshot_hash {
            Some(format!(
                "approval {approval_id} snapshot does not match the request"
            ))
        } else {
            None
        };
        if approval_status == "consumed" {
            // Already spent by an earlier execution; the conditional update below stays as the
            // in-transaction guard for races this read cannot see.
            tx.rollback().await.map_err(unavailable)?;
            return Err(StorageError::Conflict {
                resource: format!("approval {approval_id} already consumed"),
            });
        }
        if let Some(reason) = approval_problem {
            tx.rollback().await.map_err(unavailable)?;
            return Err(StorageError::PreconditionFailed { reason });
        }
        let attempt_session = sqlx::query_scalar::<_, String>(
            "SELECT session_id FROM attempts WHERE id = ? AND task_id = ?",
        )
        .bind(operation.attempt_id.as_str())
        .bind(operation.task_id.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_row)?;
        if attempt_session.as_deref() != Some(request.session_id.as_str()) {
            tx.rollback().await.map_err(unavailable)?;
            return Err(StorageError::PreconditionFailed {
                reason: format!(
                    "session does not match attempt {} of task {}",
                    operation.attempt_id, operation.task_id
                ),
            });
        }
        // Issue and consume the ticket here. A row with this id may never pre-exist: a replay
        // or a legacy row is rejected, never overwritten.
        let issued = sqlx::query(
            "INSERT INTO sandbox_tickets
             (id, approval_id, attempt_id, task_id, operation_id, session_id, tool_name,
              args_hash, workdir, snapshot_hash, allow_network, binding_version,
              expires_at, consumed_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1, ?, ?)",
        )
        .bind(ticket_id)
        .bind(approval_id)
        .bind(operation.attempt_id.as_str())
        .bind(operation.task_id.as_str())
        .bind(operation.operation_id.as_str())
        .bind(&request.session_id)
        .bind(&operation.tool_name)
        .bind(&operation.args_hash)
        .bind(&request.workdir)
        .bind(&request.snapshot_hash)
        .bind(network)
        .bind(now.saturating_add(TICKET_TTL_MILLIS as i64))
        .bind(now)
        .execute(&mut *tx)
        .await;
        if let Err(error) = issued {
            tx.rollback().await.map_err(unavailable)?;
            return Err(match map_row(error) {
                StorageError::Conflict { .. } => StorageError::Conflict {
                    resource: format!("sandbox ticket {ticket_id} already issued"),
                },
                other => other,
            });
        }
        // An approval authorizes exactly one execution (spec section 10.3 step 2): advance it
        // in the same transaction so a different ticket/operation cannot reuse it.
        let consumed = sqlx::query(
            "UPDATE approvals SET status = 'consumed' WHERE id = ? AND status = 'approved'",
        )
        .bind(approval_id)
        .execute(&mut *tx)
        .await
        .map_err(map_row)?
        .rows_affected();
        if consumed != 1 {
            tx.rollback().await.map_err(unavailable)?;
            return Err(StorageError::Conflict {
                resource: format!("approval {approval_id} already consumed"),
            });
        }
        let inserted = sqlx::query(
            "INSERT INTO operations
             (id, task_id, attempt_id, status, args_hash, tool_name, idempotency_key, claimed_at, created_at)
             VALUES (?, ?, ?, 'Pending', ?, ?, ?, NULL, ?)",
        )
        .bind(request.operation.operation_id.as_str())
        .bind(request.operation.task_id.as_str())
            .bind(request.operation.attempt_id.as_str())
        .bind(request.operation.args_hash.as_str())
        .bind(request.operation.tool_name.as_str())
        .bind(&request.idempotency_key)
        .bind(now)
        .execute(&mut *tx)
        .await;
        if let Err(error) = inserted {
            tx.rollback().await.map_err(unavailable)?;
            return Err(map_row(error));
        }
        let claimed = sqlx::query(
            "UPDATE operations
             SET status = 'Executing', claimed_at = ?
             WHERE id = ? AND status = 'Pending'",
        )
        .bind(now)
        .bind(request.operation.operation_id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(map_row)?
        .rows_affected();
        if claimed != 1 {
            tx.rollback().await.map_err(unavailable)?;
            return Err(StorageError::PreconditionFailed {
                reason: format!(
                    "operation {} is not claimable",
                    request.operation.operation_id
                ),
            });
        }
        write_event(
            &mut tx,
            &request.operation.task_id,
            &request.event_kind,
            &request.event_payload,
            now,
        )
        .await?;
        write_outbox(
            &mut tx,
            request.outbox_event_id.as_deref(),
            request.outbox_topic.as_deref(),
            &request.event_payload,
            now,
        )
        .await?;
        tx.commit().await.map_err(unavailable)
    }

    async fn complete_execution(
        &self,
        completion: OperationCompletion,
    ) -> Result<(), StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let now = completion.timestamp_millis as i64;
        let task_id: String = sqlx::query_scalar("SELECT task_id FROM operations WHERE id = ?")
            .bind(completion.operation_id.as_str())
            .fetch_one(&mut *tx)
            .await
            .map_err(map_row)?;
        let updated = sqlx::query(
            "UPDATE operations
             SET status = ?, result = ?, completed_at = ?
             WHERE id = ? AND status = 'Executing'",
        )
        .bind(completion.outcome.as_str())
        .bind(&completion.result_json)
        .bind(now)
        .bind(completion.operation_id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(map_row)?
        .rows_affected();
        if updated != 1 {
            tx.rollback().await.map_err(unavailable)?;
            return Err(StorageError::PreconditionFailed {
                reason: format!("operation {} is not Executing", completion.operation_id),
            });
        }
        let task_id = TaskId::new(task_id);
        write_event(
            &mut tx,
            &task_id,
            &completion.event_kind,
            &completion.event_payload,
            now,
        )
        .await?;
        write_outbox(
            &mut tx,
            completion.outbox_event_id.as_deref(),
            completion.outbox_topic.as_deref(),
            &completion.event_payload,
            now,
        )
        .await?;
        tx.commit().await.map_err(unavailable)
    }
}

#[async_trait::async_trait]
impl ToolOperationLedger for SqliteOperationLedger {
    async fn append_permission_denial(
        &self,
        row: crate::contracts::ports::PermissionDenial,
    ) -> Result<(), StorageError> {
        use crate::contracts::ports::{DenialExit, DenialSource};
        let source = match row.source {
            DenialSource::Acp => "acp",
            DenialSource::Governed => "governed",
            DenialSource::Probe => "probe",
        };
        let exit = match row.exit {
            DenialExit::ProbeStarted => "PROBE_STARTED",
            DenialExit::NotAttempted => "NOT_ATTEMPTED",
            DenialExit::UnverifiableTool => "DENIED_UNVERIFIABLE_TOOL",
            DenialExit::DeniedByPep => "DENIED_BY_PEP",
            DenialExit::Rejected => "REJECTED",
        };
        let timestamp =
            i64::try_from(row.timestamp_millis).map_err(|_| StorageError::PreconditionFailed {
                reason: "permission audit timestamp exceeds the SQLite integer range".into(),
            })?;
        let call = row.call_hash.as_deref().unwrap_or_default();
        let mut tx = begin_immediate(&self.pool).await?;
        // BEGIN IMMEDIATE serializes this comparison with the insert. A probe
        // binds one terminal outcome even if a second request changes call id.
        let comparison = if row.source == DenialSource::Probe {
            "SELECT session_hash = ?1 AND call_hash = ?2 AND tool_hash = ?3
                    AND input_hash = ?4 AND exit_class = ?5
             FROM permission_denials WHERE source = ?6 AND scope_hash = ?7
               AND (exit_class = 'PROBE_STARTED') = (?5 = 'PROBE_STARTED')"
        } else {
            // An ACP engine can serve many sessions. Use the full call key.
            "SELECT tool_hash = ?3 AND input_hash = ?4 AND exit_class = ?5
             FROM permission_denials WHERE source = ?6 AND scope_hash = ?7
               AND session_hash = ?1 AND call_hash = ?2"
        };
        let existing = sqlx::query_scalar::<_, bool>(comparison)
            .bind(&row.session_hash)
            .bind(call)
            .bind(&row.tool_hash)
            .bind(&row.input_hash)
            .bind(exit)
            .bind(source)
            .bind(&row.scope_hash)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_row)?;
        if let Some(identical) = existing {
            if !identical {
                tx.rollback().await.map_err(unavailable)?;
                return Err(StorageError::Conflict {
                    resource: "permission denial binding".into(),
                });
            }
        } else {
            sqlx::query(
                "INSERT INTO permission_denials
                 (source, scope_hash, session_hash, call_hash, tool_hash, input_hash, exit_class, created_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(source)
            .bind(&row.scope_hash)
            .bind(&row.session_hash)
            .bind(call)
            .bind(&row.tool_hash)
            .bind(&row.input_hash)
            .bind(exit)
            .bind(timestamp)
            .execute(&mut *tx)
            .await
            .map_err(map_row)?;
        }
        tx.commit().await.map_err(unavailable)
    }

    async fn begin_tool_operation(&self, start: ToolOperationStart) -> Result<(), StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let now = i64::try_from(start.timestamp_millis).map_err(|_| {
            StorageError::PreconditionFailed {
                reason: "tool operation timestamp exceeds the SQLite integer range".to_string(),
            }
        })?;
        if start.operation_id.as_str().is_empty()
            || start.session_id.is_empty()
            || start.tool_name.is_empty()
            || start.args_hash.is_empty()
        {
            tx.rollback().await.map_err(unavailable)?;
            return Err(StorageError::PreconditionFailed {
                reason: "tool operation start has an empty binding field".to_string(),
            });
        }
        let running = sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ? AND status = 'running')",
        )
        .bind(start.task_id.as_str())
        .fetch_one(&mut *tx)
        .await
        .map_err(map_row)?;
        if running != 1 {
            tx.rollback().await.map_err(unavailable)?;
            return Err(StorageError::PreconditionFailed {
                reason: format!("task {} is not Running", start.task_id),
            });
        }
        // The Engine creates the Session (and therefore its Session ID) inside `create_session`,
        // after the Attempt exists. Validate the Attempt/Task ownership here and record the
        // runtime Session ID on the operation row; Attempt-to-Session dispatch binding is owned
        // by the dispatch layer.
        let attempt_belongs_to_task = sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM attempts WHERE id = ? AND task_id = ?)",
        )
        .bind(start.attempt_id.as_str())
        .bind(start.task_id.as_str())
        .fetch_one(&mut *tx)
        .await
        .map_err(map_row)?;
        if attempt_belongs_to_task != 1 {
            tx.rollback().await.map_err(unavailable)?;
            return Err(StorageError::PreconditionFailed {
                reason: format!(
                    "attempt {} does not belong to task {}",
                    start.attempt_id, start.task_id
                ),
            });
        }
        let inserted = sqlx::query(
            "INSERT INTO operations
             (id, task_id, attempt_id, status, args_hash, tool_name, idempotency_key,
              session_id, claimed_at, created_at)
             VALUES (?, ?, ?, 'Executing', ?, ?, ?, ?, ?, ?)",
        )
        .bind(start.operation_id.as_str())
        .bind(start.task_id.as_str())
        .bind(start.attempt_id.as_str())
        .bind(start.args_hash.as_str())
        .bind(start.tool_name.as_str())
        .bind(start.idempotency_key.as_deref())
        .bind(start.session_id.as_str())
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await;
        if let Err(error) = inserted {
            tx.rollback().await.map_err(unavailable)?;
            return Err(map_row(error));
        }
        let payload = serde_json::json!({
            "operation_id": start.operation_id.as_str(),
            "tool_name": start.tool_name,
            "session_id": start.session_id,
        })
        .to_string();
        write_event(
            &mut tx,
            &start.task_id,
            "operation_executing",
            &payload,
            now,
        )
        .await?;
        tx.commit().await.map_err(unavailable)
    }

    async fn finish_tool_operation(&self, finish: ToolOperationFinish) -> Result<(), StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let now = i64::try_from(finish.timestamp_millis).map_err(|_| {
            StorageError::PreconditionFailed {
                reason: "tool operation timestamp exceeds the SQLite integer range".to_string(),
            }
        })?;
        if finish.outcome == OperationOutcome::Cancelled
            && finish
                .cancellation_reason
                .as_deref()
                .is_none_or(|reason| reason.trim().is_empty())
        {
            tx.rollback().await.map_err(unavailable)?;
            return Err(StorageError::PreconditionFailed {
                reason: "a cancelled operation requires a cancellation record".to_string(),
            });
        }
        let task_id: Option<String> =
            sqlx::query_scalar::<_, String>("SELECT task_id FROM operations WHERE id = ?")
                .bind(finish.operation_id.as_str())
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_row)?;
        let Some(task_id) = task_id else {
            tx.rollback().await.map_err(unavailable)?;
            return Err(StorageError::NotFound {
                entity: "operation".to_string(),
                id: finish.operation_id.to_string(),
            });
        };
        let updated = sqlx::query(
            "UPDATE operations
             SET status = ?, result = ?, completed_at = ?
             WHERE id = ? AND status = 'Executing'",
        )
        .bind(finish.outcome.as_str())
        .bind(finish.result_json.as_deref())
        .bind(now)
        .bind(finish.operation_id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(map_row)?
        .rows_affected();
        if updated != 1 {
            tx.rollback().await.map_err(unavailable)?;
            return Err(StorageError::PreconditionFailed {
                reason: format!("operation {} is not Executing", finish.operation_id),
            });
        }
        let (event_kind, payload) = match finish.outcome {
            OperationOutcome::Cancelled => (
                "operation_cancelled",
                serde_json::json!({
                    "operation_id": finish.operation_id.as_str(),
                    "cancelled": true,
                    "reason": finish.cancellation_reason.unwrap_or_default(),
                })
                .to_string(),
            ),
            outcome => (
                "operation_finished",
                serde_json::json!({
                    "operation_id": finish.operation_id.as_str(),
                    "status": outcome.as_str(),
                })
                .to_string(),
            ),
        };
        write_event(&mut tx, &TaskId::new(task_id), event_kind, &payload, now).await?;
        tx.commit().await.map_err(unavailable)
    }
}

/// SQLite outbox with at-least-once delivery.
#[derive(Debug, Clone)]
pub struct SqliteOutbox {
    pool: SqlitePool,
}

impl SqliteOutbox {
    /// Builds the adapter over an already-migrated pool.
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

#[async_trait::async_trait]
impl OutboxRepository for SqliteOutbox {
    async fn append(&self, message: OutboxMessage) -> Result<(), StorageError> {
        sqlx::query(
            "INSERT INTO outbox (event_id, topic, payload, created_at) VALUES (?, ?, ?, ?)",
        )
        .bind(message.event_id)
        .bind(message.topic)
        .bind(message.payload)
        .bind(message.created_at_millis as i64)
        .execute(&self.pool)
        .await
        .map_err(map_row)?;
        Ok(())
    }

    async fn pending(&self) -> Result<Vec<OutboxMessage>, StorageError> {
        let rows = sqlx::query_as::<_, (String, String, String, i64)>(
            "SELECT event_id, topic, payload, created_at FROM outbox
             WHERE published_at IS NULL ORDER BY created_at, event_id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_row)?;
        Ok(rows
            .into_iter()
            .map(|(event_id, topic, payload, created_at)| OutboxMessage {
                event_id,
                topic,
                payload,
                created_at_millis: created_at as u64,
            })
            .collect())
    }

    async fn mark_published(
        &self,
        event_id: &str,
        published_at_millis: u64,
    ) -> Result<(), StorageError> {
        sqlx::query("UPDATE outbox SET published_at = ? WHERE event_id = ?")
            .bind(published_at_millis as i64)
            .bind(event_id)
            .execute(&self.pool)
            .await
            .map_err(map_row)?;
        Ok(())
    }
}

// Recovery has its own transition table (spec §12.2). Keep its notifications
// in the same transaction, including children created before their parent parked.
async fn reconcile_task(
    tx: &mut sqlx::SqliteConnection,
    id: &TaskId,
    from: &str,
    to: &str,
    reason: &str,
    now: i64,
) -> Result<String, StorageError> {
    let changed =
        sqlx::query("UPDATE tasks SET status = ?, updated_at = ? WHERE id = ? AND status = ?")
            .bind(to)
            .bind(now)
            .bind(id.as_str())
            .bind(from)
            .execute(&mut *tx)
            .await
            .map_err(map_row)?
            .rows_affected();
    if changed != 1 {
        return Err(StorageError::Conflict {
            resource: "task reconciliation".into(),
        });
    }
    let mut payload = serde_json::json!({
        "task_id": id.as_str(), "from": from, "to": to, "reason": reason
    });
    // Recovery later prunes approvals. Never infer a sole suspension cause from
    // their absence on a subsequent boot or from the reason code alone.
    if from == "running"
        && reason == "uncertain_operation"
        && let Some(digest) = super::reconciliation::witness(tx, id).await?
    {
        payload["sole_operation_digest"] = digest.into();
    }
    let payload = payload.to_string();
    let seq = write_event(tx, id, "reconciled", &payload, now).await?;
    // Scope both notifications to this recovery. A second interruption after a human
    // resume must not collide with the first notice, even if it was already consumed.
    let event_id = format!("task-reconciled-{id}-{seq}");
    write_outbox(tx, Some(&event_id), Some("task.lifecycle"), &payload, now).await?;
    Ok(event_id)
}

// AgentInbox accepts caller-supplied keys, including those of already consumed messages.
// BEGIN IMMEDIATE keeps a free key reserved until the notice and recovery commit together.
async fn recovery_notice_key(
    tx: &mut sqlx::SqliteConnection,
    parent: &str,
    event_id: &str,
) -> Result<String, StorageError> {
    let mut key = event_id.to_owned();
    let mut suffix = 0_u64;
    while sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM agent_inbox WHERE parent_task_id = ? AND key = ?)",
    )
    .bind(parent)
    .bind(&key)
    .fetch_one(&mut *tx)
    .await
    .map_err(map_row)?
    {
        suffix += 1;
        key = format!("{event_id}:{suffix}");
    }
    Ok(key)
}

/// SQLite startup reconciliation (spec §12). One idempotent pass, `BEGIN IMMEDIATE`.
#[derive(Debug, Clone)]
pub struct SqliteStartupReconciliation {
    pool: SqlitePool,
}

impl SqliteStartupReconciliation {
    /// Builds the reconciler over an already-migrated pool.
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Reconciles as of an explicit epoch-millisecond time, for deterministic tests; the
    /// trait method uses the wall clock because the persisted deadline is one (RFC §2.4).
    pub async fn startup_reconciliation_at(
        &self,
        now_millis: u64,
    ) -> Result<ReconciliationReport, StorageError> {
        let now = i64::try_from(now_millis).map_err(|_| StorageError::PreconditionFailed {
            reason: "reconciliation time exceeds the SQLite integer range".into(),
        })?;
        let mut tx = begin_immediate(&self.pool).await?;
        let operations_unknown = sqlx::query(
            "UPDATE operations SET status = 'Unknown', completed_at = NULL WHERE status = 'Executing'",
        )
        .execute(&mut *tx)
        .await
        .map_err(map_row)?
        .rows_affected() as usize;

        // Child creation can commit before the parent parks. Classify each task once by
        // its persisted lineage, independently of how its parent recovers (RFC 0006 §2.2).
        let tasks = sqlx::query_as::<_, (String, String, Option<String>)>(
            "SELECT t.id, t.status, s.parent_task_id FROM tasks t
             LEFT JOIN subtasks s ON s.task_id = t.id
             WHERE t.status IN ('running', 'waiting_approval', 'waiting_children')
                OR (t.status = 'queued' AND s.parent_task_id IS NOT NULL)
             ORDER BY t.id",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(map_row)?;
        let mut tasks_requeued = 0;
        let mut tasks_suspended = 0;
        for (id, status, parent_id) in tasks {
            let task_id = TaskId::new(id);
            // reserve_dispatch records the operation on the parent and opens
            // attempt-<operation_id> on the child. An unfinished dispatch takes
            // precedence over any approval; a closed attempt cannot block a new one.
            let uncertain = sqlx::query_scalar::<_, i64>(
                "SELECT EXISTS(
                     SELECT 1 FROM operations WHERE task_id = ?1 AND status IN ('Executing', 'Unknown')
                 ) OR EXISTS(
                     SELECT 1 FROM dispatches d
                     JOIN operations o ON o.id = d.operation_id
                     JOIN attempts a ON a.id = 'attempt-' || d.operation_id AND a.task_id = d.child_task_id
                     WHERE d.child_task_id = ?1 AND o.status = 'Unknown' AND a.ended_at IS NULL
                 )",
            )
            .bind(task_id.as_str())
            .fetch_one(&mut *tx)
            .await
            .map_err(map_row)?;
            // A parent parked in WaitingChildren cannot be woken after a restart: its in-memory
            // worker handles are gone, so the park is a reconciliation anomaly (RFC §2.1).
            // A Task parked in WaitingApproval survives a restart while its wait is still
            // open and undecided: the deadline is persisted and keeps counting, so it is
            // neither reset nor cut short here (RFC §2.4). A wait is live only while an
            // approval is still `requested` and inside its deadline; a decided or expired
            // approval, or a `waiting_approval` Task with no open approval at all, cannot be
            // resumed safely and suspends.
            if status == "waiting_approval" && uncertain == 0 {
                let open_wait = sqlx::query_scalar::<_, i64>(
                    "SELECT EXISTS(SELECT 1 FROM approvals
                     WHERE task_id = ? AND status = 'requested' AND deadline_at IS NOT NULL
                       AND deadline_at > ?)
                     OR EXISTS(SELECT 1 FROM approvals
                      WHERE task_id = ? AND status = 'requested' AND deadline_at IS NULL)",
                )
                .bind(task_id.as_str())
                .bind(now)
                .bind(task_id.as_str())
                .fetch_one(&mut *tx)
                .await
                .map_err(map_row)?;
                if open_wait != 0 {
                    continue;
                }
            }
            let (target, reason) = match (uncertain, status.as_str()) {
                (1, _) => ("needs_human_check", "uncertain_operation"),
                (_, "queued") => ("needs_human_check", "queued_child_at_restart"),
                // Dispatch is ledgered against the parent. Requeueing the running child
                // first would make it replayable and record two recovery transitions.
                (_, "running") if parent_id.is_some() => {
                    ("needs_human_check", "interrupted_child_at_restart")
                }
                // A successful external write can commit before its attempt finishes.
                // Only the interrupted attempt is unsafe to replay (spec §12.2).
                (_, "running") => {
                    let interrupted_success = sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS(
                            SELECT 1 FROM operations o
                            JOIN attempts a ON a.id = o.attempt_id AND a.task_id = o.task_id
                            WHERE o.task_id = ? AND o.status = 'Succeeded' AND a.ended_at IS NULL
                        )",
                    )
                    .bind(task_id.as_str())
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(map_row)?;
                    if interrupted_success {
                        ("needs_human_check", "interrupted_after_success")
                    } else {
                        ("queued", "interrupted_at_restart")
                    }
                }
                (_, "waiting_children") => ("needs_human_check", "parked_at_restart"),
                _ => ("needs_human_check", "approval_not_resumable"),
            };
            let event_id = reconcile_task(&mut tx, &task_id, &status, target, reason, now).await?;
            if target == "queued" {
                tasks_requeued += 1;
            } else {
                tasks_suspended += 1;
            }
            // A dispatched child can itself be parked on an approval or on grandchildren.
            // Every child suspended by this pass notifies its own immediate parent.
            let Some(parent) = parent_id else {
                continue;
            };
            let notice_key = recovery_notice_key(&mut tx, &parent, &event_id).await?;
            let seq = sqlx::query_scalar::<_, i64>(
                "INSERT INTO orchestration_seq (parent_task_id, last_seq) VALUES (?, 1)
                 ON CONFLICT(parent_task_id) DO UPDATE SET last_seq = last_seq + 1
                 RETURNING last_seq",
            )
            .bind(parent.as_str())
            .fetch_one(&mut *tx)
            .await
            .map_err(map_row)?;
            sqlx::query(
                "INSERT INTO agent_inbox
                 (parent_task_id, key, child_task_id, kind, seq, created_at_millis)
                 VALUES (?, ?, ?, 'notice', ?, ?)",
            )
            .bind(parent.as_str())
            .bind(notice_key)
            .bind(task_id.as_str())
            .bind(seq)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(map_row)?;
        }

        // Expired leases take precedence so a row is never counted twice.
        let expired_locks_removed = sqlx::query("DELETE FROM resource_locks WHERE expires_at <= ?")
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(map_row)?
            .rows_affected() as usize;
        let orphan_locks_removed = sqlx::query(
            "DELETE FROM resource_locks WHERE NOT EXISTS (
                SELECT 1 FROM tasks WHERE tasks.id = resource_locks.owner_task_id AND status = 'running'
            )",
        )
        .execute(&mut *tx).await.map_err(map_row)?.rows_affected() as usize;
        sqlx::query(
            "DELETE FROM sandbox_tickets
             WHERE approval_id IN (
                 SELECT approvals.id FROM approvals
                 JOIN tasks ON tasks.id = approvals.task_id
                 WHERE tasks.status != 'waiting_approval'
             )",
        )
        .execute(&mut *tx)
        .await
        .map_err(map_row)?;
        let orphan_approvals_closed = sqlx::query(
            "DELETE FROM approvals
             WHERE task_id IN (SELECT id FROM tasks WHERE status != 'waiting_approval')",
        )
        .execute(&mut *tx)
        .await
        .map_err(map_row)?
        .rows_affected() as usize;
        let pending_outbox =
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM outbox WHERE published_at IS NULL")
                .fetch_one(&mut *tx)
                .await
                .map_err(map_row)? as usize;
        tx.commit().await.map_err(unavailable)?;
        Ok(ReconciliationReport {
            operations_unknown,
            tasks_requeued,
            tasks_suspended,
            expired_locks_removed,
            orphan_locks_removed,
            orphan_approvals_closed,
            pending_outbox,
        })
    }
}

#[async_trait::async_trait]
impl StartupReconciliation for SqliteStartupReconciliation {
    async fn startup_reconciliation(&self) -> Result<ReconciliationReport, StorageError> {
        // Wall clock, because the persisted approval deadline is a wall-clock value (RFC §2.4).
        let now_millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or(0);
        self.startup_reconciliation_at(now_millis).await
    }
}

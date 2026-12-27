// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! SQLite adapter that fuses human Operation review with Task closure.
//!
//! Reviews are append-only and are accepted only while the uncertain execution fact is
//! still unresolved. The `BEGIN IMMEDIATE` transaction keeps the review audit, Operation
//! review status, Task state transition, Task event, Outbox record and release of locks,
//! approvals and sandbox tickets all-or-nothing.

use sqlx::SqlitePool;

use crate::contracts::errors::StorageError;
use crate::contracts::models::{
    AttemptId, OperationId, OperationReviewOutcome, OperationReviewStatus, TaskId, TaskStatus,
};
use crate::contracts::operation_review::{ReviewTarget, ReviewTargetLookup};
use crate::contracts::ports::{OperationReviewRepository, OperationReviewRequest};
use crate::contracts::reconciliation::Candidate;
use crate::domain::task_fsm::is_allowed;

use super::{begin_immediate, busy_as_conflict};

fn rejected(reason: String) -> StorageError {
    StorageError::OperationReviewRejected { reason }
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
    .map_err(busy_as_conflict)
}

/// SQLite Operation review repository: one atomic review and closure transaction.
#[derive(Clone)]
pub struct SqliteOperationReviewRepository {
    pool: SqlitePool,
    guard: ReviewGuard,
}

#[derive(Clone)]
enum ReviewGuard {
    TrustedCaller,
    Human(ReviewTarget),
    Automatic(Candidate, std::sync::Arc<dyn Fn() -> bool + Send + Sync>),
}

impl std::fmt::Debug for SqliteOperationReviewRepository {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteOperationReviewRepository")
            .finish_non_exhaustive()
    }
}

impl SqliteOperationReviewRepository {
    /// Builds the adapter over an already-migrated pool.
    pub fn new(pool: SqlitePool) -> Self {
        Self {
            pool,
            guard: ReviewGuard::TrustedCaller,
        }
    }

    /// Pin this submission to the operation whose evidence the host checked.
    pub(crate) fn for_target(&self, target: ReviewTarget) -> Self {
        Self {
            pool: self.pool.clone(),
            guard: ReviewGuard::Human(target),
        }
    }

    /// Bind a system review to the startup snapshot. This cannot be selected by HTTP input.
    pub(crate) fn for_candidate(
        &self,
        candidate: Candidate,
        binding_is_current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            pool: self.pool.clone(),
            guard: ReviewGuard::Automatic(candidate, std::sync::Arc::new(binding_is_current)),
        }
    }
}

#[async_trait::async_trait]
impl ReviewTargetLookup for SqliteOperationReviewRepository {
    async fn lookup(
        &self,
        operation_id: &OperationId,
    ) -> Result<Option<ReviewTarget>, StorageError> {
        let row = sqlx::query_as::<_, (String, String, String, String)>(
            "SELECT task_id, attempt_id, tool_name, args_hash FROM operations WHERE id = ?",
        )
        .bind(operation_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(busy_as_conflict)?;
        Ok(
            row.map(|(task, attempt, tool_name, args_hash)| ReviewTarget {
                operation_id: operation_id.clone(),
                task_id: TaskId::new(task),
                attempt_id: AttemptId::new(attempt),
                tool_name,
                args_hash,
            }),
        )
    }
}

#[async_trait::async_trait]
impl OperationReviewRepository for SqliteOperationReviewRepository {
    async fn submit(&self, review: OperationReviewRequest) -> Result<(), StorageError> {
        let now = i64::try_from(review.reviewed_at_millis).map_err(|_| {
            rejected("reviewed_at_millis exceeds the SQLite integer range".to_string())
        })?;
        let task_status = match review.outcome {
            OperationReviewOutcome::ConfirmedSuccess => TaskStatus::Queued,
            OperationReviewOutcome::ConfirmedFailure | OperationReviewOutcome::ManuallyClosed => {
                TaskStatus::Cancelled
            }
        };

        let mut tx = begin_immediate(&self.pool).await?;
        let operation = sqlx::query_as::<_, (String, String, String, String, String, String)>(
            "SELECT task_id, attempt_id, status, review_status, tool_name, args_hash
             FROM operations
             WHERE id = ? AND task_id = ?",
        )
        .bind(review.operation_id.as_str())
        .bind(review.task_id.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;

        let Some((stored_task_id, attempt_id, operation_status, review_status, tool, args_hash)) =
            operation
        else {
            tx.rollback().await.map_err(busy_as_conflict)?;
            return Err(rejected(format!(
                "operation {} is not owned by task {}",
                review.operation_id, review.task_id
            )));
        };

        // Evidence validation may have awaited the host. Recheck the exact binding
        // under the write lock so a stale voucher cannot settle a different call.
        let bound = match &self.guard {
            ReviewGuard::TrustedCaller => true,
            ReviewGuard::Human(target) => {
                target.operation_id == review.operation_id
                    && target.task_id == review.task_id
                    && target.attempt_id.as_str() == attempt_id
                    && target.tool_name == tool
                    && target.args_hash == args_hash
            }
            ReviewGuard::Automatic(candidate, binding_is_current) => candidate.operation_id
                == review.operation_id
                && candidate.task_id == review.task_id
                && review.outcome != OperationReviewOutcome::ManuallyClosed
                && review.evidence_type
                    == crate::contracts::models::OperationReviewEvidenceType::ReadOnlyExternalQuery
                && review.reviewer.starts_with("system:")
                && super::reconciliation::still_eligible(&mut tx, candidate).await?
                && binding_is_current(),
        };
        if !bound {
            tx.rollback().await.map_err(busy_as_conflict)?;
            return Err(rejected("review target changed".into()));
        }

        if operation_status != "Unknown"
            || review_status != OperationReviewStatus::Unreviewed.as_str()
        {
            tx.rollback().await.map_err(busy_as_conflict)?;
            return Err(rejected(format!(
                "operation {} is not an unreviewed Unknown operation",
                review.operation_id
            )));
        }
        let task_status_text =
            sqlx::query_scalar::<_, String>("SELECT status FROM tasks WHERE id = ? AND status = ?")
                .bind(stored_task_id.as_str())
                .bind(TaskStatus::NeedsHumanCheck.as_str())
                .fetch_optional(&mut *tx)
                .await
                .map_err(busy_as_conflict)?;

        let Some(task_status_text) = task_status_text else {
            tx.rollback().await.map_err(busy_as_conflict)?;
            return Err(rejected(format!(
                "task {} is not NeedsHumanCheck",
                review.task_id
            )));
        };

        let task_id = TaskId::new(stored_task_id);
        let actual_task_status = TaskStatus::parse(&task_status_text).ok_or_else(|| {
            rejected(format!(
                "task {} has an unrecognized status {}",
                task_id, task_status_text
            ))
        })?;
        if !is_allowed(actual_task_status, task_status) {
            tx.rollback().await.map_err(busy_as_conflict)?;
            return Err(rejected(format!(
                "task {} cannot transition from {} to {}",
                task_id,
                actual_task_status.as_str(),
                task_status.as_str()
            )));
        }

        // This transaction moves the Task without going through commit_transition.
        // The review resolves only its target. Check all other attempts under the
        // same write lock before recording a decision or releasing any resources.
        let blocked = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (
                SELECT 1 FROM operations
                WHERE task_id = ? AND id <> ?
                  AND (status = 'Executing'
                       OR (status = 'Unknown' AND (
                           review_status = 'Unreviewed'
                           OR (? AND review_status <> 'ConfirmedSuccess')
                       )))
             )",
        )
        .bind(task_id.as_str())
        .bind(review.operation_id.as_str())
        .bind(task_status == TaskStatus::Queued)
        .fetch_one(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        if blocked {
            tx.rollback().await.map_err(busy_as_conflict)?;
            return Err(rejected(
                "another operation prevents the requested task transition".to_string(),
            ));
        }

        let reviewed = sqlx::query(
            "UPDATE operations
             SET review_status = ?
             WHERE id = ? AND task_id = ? AND status = 'Unknown'
               AND review_status = ?",
        )
        .bind(review.outcome.as_str())
        .bind(review.operation_id.as_str())
        .bind(review.task_id.as_str())
        .bind(OperationReviewStatus::Unreviewed.as_str())
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?
        .rows_affected();
        if reviewed != 1 {
            tx.rollback().await.map_err(busy_as_conflict)?;
            return Err(rejected(format!(
                "operation {} changed during review",
                review.operation_id
            )));
        }

        let inserted = sqlx::query(
            "INSERT INTO operation_reviews
             (review_id, operation_id, reviewer, reviewed_at, review_outcome, evidence_type, evidence_ref)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(review.review_id.as_str())
        .bind(review.operation_id.as_str())
        .bind(&review.reviewer)
        .bind(now)
        .bind(review.outcome.as_str())
        .bind(review.evidence_type.as_str())
        .bind(&review.evidence_ref)
        .execute(&mut *tx)
        .await;
        if let Err(error) = inserted {
            tx.rollback().await.map_err(busy_as_conflict)?;
            return Err(busy_as_conflict(error));
        }

        let event_kind = format!("operation_review_{}", review.outcome.as_str());
        let event_payload = serde_json::json!({
            "operation_id": review.operation_id.as_str(),
            "review_id": review.review_id.as_str(),
            "reviewer": review.reviewer,
            "outcome": review.outcome.as_str(),
            "evidence_type": review.evidence_type.as_str(),
            "evidence_ref": review.evidence_ref,
        })
        .to_string();
        let event_seq = next_event_seq(&mut tx, &task_id).await?;
        sqlx::query(
            "INSERT INTO task_events (task_id, seq, kind, payload, created_at)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(task_id.as_str())
        .bind(event_seq)
        .bind(&event_kind)
        .bind(&event_payload)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;

        let outbox_event_id = format!("operation-review-{}", review.review_id.as_str());
        sqlx::query(
            "INSERT INTO outbox (event_id, topic, payload, created_at)
             VALUES (?, ?, ?, ?)",
        )
        .bind(&outbox_event_id)
        .bind("task.operation_review")
        .bind(&event_payload)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;

        let moved = sqlx::query(
            "UPDATE tasks
             SET status = ?, updated_at = ?
             WHERE id = ? AND status = ?",
        )
        .bind(task_status.as_str())
        .bind(now)
        .bind(task_id.as_str())
        .bind(actual_task_status.as_str())
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?
        .rows_affected();
        if moved != 1 {
            tx.rollback().await.map_err(busy_as_conflict)?;
            return Err(rejected(format!("task {} changed during review", task_id)));
        }

        sqlx::query("DELETE FROM sandbox_tickets WHERE approval_id IN (SELECT id FROM approvals WHERE task_id = ?)")
            .bind(task_id.as_str())
            .execute(&mut *tx)
            .await
            .map_err(busy_as_conflict)?;
        sqlx::query("DELETE FROM approvals WHERE task_id = ?")
            .bind(task_id.as_str())
            .execute(&mut *tx)
            .await
            .map_err(busy_as_conflict)?;
        sqlx::query("DELETE FROM resource_locks WHERE owner_task_id = ? AND owner_attempt_id = ?")
            .bind(task_id.as_str())
            .bind(attempt_id)
            .execute(&mut *tx)
            .await
            .map_err(busy_as_conflict)?;

        tx.commit().await.map_err(busy_as_conflict)?;
        Ok(())
    }
}

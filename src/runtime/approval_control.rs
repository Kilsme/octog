// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Approval gate and Worktree-state validation (spec section 10).

use tokio_util::sync::CancellationToken;

use crate::contracts::errors::{ApprovalError, LockError, StorageError};
use crate::contracts::models::{ApprovalId, AttemptId, TaskId, TaskStatus};
use crate::contracts::ports::{
    ApprovalDecision, ApprovalRecord, ApprovalRepository, OperationExecutionRequest,
    OperationRepository, ResourceLockRepository, TaskRepository, TaskTransition, WorktreeSnapshot,
    WorktreeStatePort, WorktreeStateValidator, WorktreeValidation,
};
use crate::kernel::scoped_token::RevocationState;
use crate::kernel::scoped_token::ScopedTokenManager;
use crate::kernel::scoped_token::ScopedTokenValue;
use crate::runtime::resource_lock::ResourceArbiter;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use tracing::error;

/// State produced by an approval decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalOutcome {
    /// Approval recorded; the Task returns to the scheduler queue.
    Granted,
    /// Approval declined; the Task moves to human review.
    Denied,
    /// Worktree validation failed; the Task moves to human review.
    NeedsHumanCheck,
}

/// Result of the single fail-closed resume entry (spec section 10.3-10.4).
///
/// Every variant except [`ResumeOutcome::Executing`] means "no execution authority was
/// granted": the ticket is untouched and no external tool may be called.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeOutcome {
    /// Locks are held, the Worktree matched and the Operation is `Executing`.
    Executing,
    /// Worktree drift or unknowable Worktree state: the Task is now `NeedsHumanCheck`.
    NeedsHumanCheck {
        /// Sanitized reason recorded in the Task event.
        reason: String,
    },
    /// Another Task holds a required resource; the Task stays `Running` for the scheduler.
    LockConflict {
        /// Contested resource key.
        key: String,
        /// Current holder.
        owner: String,
    },
    /// The bounded lock wait elapsed without acquiring every resource; nothing was consumed.
    LockTimeout {
        /// Wait budget that elapsed, in milliseconds.
        millis: u64,
    },
    /// The Task holds unexpired leases that are not part of this resume's request; nothing
    /// was acquired, released or consumed.
    TaskHoldsResources {
        /// First held key outside the requested set, in stable order.
        key: String,
    },
    /// The caller cancelled before the ticket was consumed.
    Cancelled,
    /// The Task is not `Running` (terminal or otherwise), so nothing was attempted.
    TaskNotRunning {
        /// Status found in the ledger.
        status: TaskStatus,
    },
    /// The approval is missing, belongs to another Task or was never granted.
    ApprovalNotGranted {
        /// Approval identifier.
        approval_id: String,
    },
}

/// Inputs of one resume attempt.
#[derive(Debug, Clone)]
pub struct ResumeRequest {
    /// Approval whose grant authorizes the resume.
    pub approval_id: ApprovalId,
    /// Resource keys the Task needs; acquired all-or-nothing before any validation.
    pub resource_keys: Vec<String>,
    /// Approved Worktree snapshot.
    pub expected_snapshot: WorktreeSnapshot,
    /// Workdir the snapshot was taken in.
    pub workdir: String,
    /// Upper bound on the lock wait supplied by the caller's clock.
    pub lock_wait_timeout_millis: u64,
    /// Fused consume-and-execute transaction to run once every check passed.
    pub execution: OperationExecutionRequest,
    /// Caller's cancellation token.
    pub cancellation: CancellationToken,
}

/// Process-wide, in-process approval guards keyed by Task.
///
/// Entries hold only a `Weak` reference, so a Task whose guard nobody holds or waits for is
/// evicted on the next lookup. The registry serializes `resume` and `decide` calls inside one
/// process only: driving the same Task from several processes against one database is out of scope (the
/// service is single-instance). Durable guards against double execution are the Task being
/// `Running`, the approval being `consumed` and the Operation conditional update.
static RESUME_GUARDS: OnceLock<Mutex<HashMap<TaskId, Weak<tokio::sync::Mutex<()>>>>> =
    OnceLock::new();

fn task_guard(task_id: &TaskId) -> Arc<tokio::sync::Mutex<()>> {
    let registry = RESUME_GUARDS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guards = registry.lock().expect("resume guard registry");
    guards.retain(|_, guard| guard.strong_count() > 0);
    if let Some(guard) = guards.get(task_id).and_then(Weak::upgrade) {
        return guard;
    }
    let guard = Arc::new(tokio::sync::Mutex::new(()));
    guards.insert(task_id.clone(), Arc::downgrade(&guard));
    guard
}

/// Waits for the Task guard; cancellable.
async fn task_guard_wait(
    task_id: &TaskId,
    cancellation: &CancellationToken,
) -> Option<tokio::sync::OwnedMutexGuard<()>> {
    let guard = task_guard(task_id);
    let acquired = tokio::select! {
        acquired = guard.lock_owned() => Some(acquired),
        _ = cancellation.cancelled() => None,
    };
    acquired
}

/// Resumes a granted Task through the only path that may consume its ticket.
///
/// Calls are serialized per Task process-wide (see [`RESUME_GUARDS`]), across every
/// `ApprovalResume` instance over the same ledger: concurrent resumes of one Task cannot both
/// pass the pre-checks and then have the loser release the winner's Attempt-owned locks. This
/// guard is in-process only; the durable guards remain the Operation conditional update inside
/// `begin_execution`, the `consumed` approval and the Task being `Running`.
#[derive(Debug)]
pub struct ApprovalResume<A, T, L, W, O> {
    approvals: A,
    tasks: T,
    locks: ResourceArbiter<L>,
    worktree: W,
    operations: O,
    tokens: Arc<Mutex<ScopedTokenManager>>,
}

/// Parameters for atomically entering the approval-waiting state.
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    /// Task to suspend.
    pub task_id: TaskId,
    /// Attempt whose approval context is recorded.
    pub attempt_id: AttemptId,
    /// Approval identifier.
    pub approval_id: ApprovalId,
    /// Worktree HEAD expected by the approval.
    pub worktree_head: String,
    /// Canonical snapshot hash expected by the approval.
    pub snapshot_hash: String,
    /// Epoch-millisecond request timestamp.
    pub now_millis: u64,
    /// Tokens that must be revoked after the durable commit.
    pub revoked_tokens: Vec<String>,
}

/// Atomic approval entry and scheduler-safe resumption.
#[derive(Debug)]
pub struct ApprovalControl<A, T> {
    approvals: A,
    tasks: T,
    tokens: Arc<Mutex<ScopedTokenManager>>,
    /// Persisted wait deadline of every approval this gate records (`ask_timeout`,
    /// RFC 0006 §2.4). `None` waits without a timeout. In milliseconds, because the deadline
    /// is compared against the epoch-millisecond clock it is stored with.
    ask_timeout_millis: Option<u64>,
}

/// Durable revocation state backed by an external adapter.
pub struct ExternalRevocationState<S> {
    revoked: S,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn external_revocation_queries_the_durable_adapter() {
        let queried = Arc::new(AtomicBool::new(false));
        let queried_for_state = queried.clone();
        let state = ExternalRevocationState::new(move |_token| {
            queried_for_state.store(true, Ordering::SeqCst);
            true
        });
        let token = ScopedTokenValue::parse(
            "octog_scoped_0000000000000000000000000000000000000000000000000000000000000000",
        )
        .expect("valid token shape");
        assert!(state.is_revoked(&token));
        assert!(queried.load(Ordering::SeqCst));
    }
}

impl<S> std::fmt::Debug for ExternalRevocationState<S> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("ExternalRevocationState").finish()
    }
}

impl<S> ExternalRevocationState<S>
where
    S: Fn(&ScopedTokenValue) -> bool + Send + Sync,
{
    /// Creates revocation state from a caller-supplied query.
    pub fn new(revoked: S) -> Self {
        Self { revoked }
    }
}

impl<S> RevocationState for ExternalRevocationState<S>
where
    S: Fn(&ScopedTokenValue) -> bool + Send + Sync,
{
    fn is_revoked(&self, token: &ScopedTokenValue) -> bool {
        (self.revoked)(token)
    }
}

impl<A: ApprovalRepository + Send + Sync, T: TaskRepository + Send + Sync> ApprovalControl<A, T> {
    /// Creates the gate with durable repositories and the in-process token manager.
    pub fn new(approvals: A, tasks: T, tokens: Arc<Mutex<ScopedTokenManager>>) -> Self {
        Self {
            approvals,
            tasks,
            tokens,
            ask_timeout_millis: None,
        }
    }

    /// Sets the approval wait timeout (`ask_timeout`). The unit is milliseconds; the agent
    /// spec declares it in seconds and the caller converts (RFC §2.4: the conversion must
    /// match the upstream semantics).
    #[must_use]
    pub fn with_ask_timeout_millis(mut self, ask_timeout_millis: Option<u64>) -> Self {
        self.ask_timeout_millis = ask_timeout_millis;
        self
    }

    /// Expires every approval whose persisted deadline has passed (C-10).
    ///
    /// Same rule before and after a restart: the deadline is the stored one and is never
    /// reset. Returns the expired approval ids.
    pub async fn expire_overdue(&self, now_millis: u64) -> Result<Vec<ApprovalId>, ApprovalError> {
        self.approvals
            .expire_overdue(now_millis)
            .await
            .map_err(ApprovalError::Storage)
    }

    /// Records a request and suspends the Task.
    ///
    /// The repository adapter runs the single `BEGIN IMMEDIATE` transaction that moves exactly
    /// one `Running` Task, inserts the approval and appends its ledger/outbox records; a missing
    /// or non-Running Task is reported as the storage conflict or not-found it is, never as a
    /// missing approval. In-process tokens are revoked only after the durable commit succeeds.
    pub async fn request(&self, request: ApprovalRequest) -> Result<(), ApprovalError> {
        // A signed epoch-millisecond deadline must never wrap to a time in the past.
        let deadline_at_millis = self
            .ask_timeout_millis
            .map(|timeout| {
                request
                    .now_millis
                    .checked_add(timeout)
                    .filter(|deadline| i64::try_from(*deadline).is_ok())
                    .ok_or_else(|| StorageError::PreconditionFailed {
                        reason: "approval deadline exceeds the supported timestamp range".into(),
                    })
            })
            .transpose()?;
        let approval = ApprovalRecord {
            approval_id: request.approval_id.clone(),
            task_id: request.task_id.clone(),
            attempt_id: request.attempt_id,
            status: "requested".to_string(),
            worktree_head: request.worktree_head,
            snapshot_hash: request.snapshot_hash,
            created_at_millis: request.now_millis,
            deadline_at_millis,
        };
        self.approvals
            .enter_waiting(approval, request.revoked_tokens, request.now_millis)
            .await?;
        self.tokens
            .lock()
            .expect("token manager lock")
            .apply_task_status(&request.task_id, TaskStatus::WaitingApproval);
        Ok(())
    }

    /// Applies a human decision and moves an approved Task back to the queue.
    ///
    /// The approval row is marked first; the resume path requires both `approved` and
    /// `Queued`, so a crash between the two writes leaves the Task suspended without authority.
    /// Ledger failures are surfaced as [`ApprovalError::Storage`], never as an illegal
    /// transition. Idempotent end to end: retrying the same decision after it fully committed
    /// returns the same outcome without a second event; retrying after only the approval was
    /// recorded (Task still `WaitingApproval`) applies the Task transition; a different
    /// decision, or a Task in any other state, is a `Conflict`. Calls are serialized per
    /// Task through the same process-wide guard as `resume`, so concurrent retries of one
    /// decision both observe the committed result; waiting for the guard is cancellable.
    pub async fn decide(
        &self,
        task_id: &TaskId,
        approval_id: &ApprovalId,
        granted: bool,
        now_millis: u64,
        cancellation: CancellationToken,
    ) -> Result<ApprovalOutcome, ApprovalError> {
        let approval = self.approvals.get(approval_id).await?;
        if approval.task_id != *task_id {
            return Err(ApprovalError::HashMismatch {
                approval_id: approval_id.to_string(),
            });
        }
        // Serialize concurrent retries of the same approval: the loser must observe the
        // winner's committed decision, not race it into a transition Conflict.
        let Some(_serialized) = task_guard_wait(&approval.task_id, &cancellation).await else {
            return Err(ApprovalError::Lock(LockError::Cancelled {
                task_id: approval.task_id.to_string(),
            }));
        };
        if cancellation.is_cancelled() {
            return Err(ApprovalError::Lock(LockError::Cancelled {
                task_id: approval.task_id.to_string(),
            }));
        }
        // A late decision cannot beat the next watchdog scan. Recheck under the task
        // guard so a concurrent retry of an already recorded decision stays idempotent.
        if approval
            .deadline_at_millis
            .is_some_and(|at| now_millis >= at)
            && matches!(approval.status.as_str(), "requested" | "expired")
        {
            self.expire_overdue(now_millis).await?;
            let current = self.approvals.get(approval_id).await?;
            if matches!(current.status.as_str(), "requested" | "expired") {
                return Err(ApprovalError::Expired {
                    approval_id: approval_id.to_string(),
                });
            }
        }
        let decision = self
            .approvals
            .mark_decided(approval_id, task_id, granted)
            .await?;
        let outcome = if granted {
            ApprovalOutcome::Granted
        } else {
            ApprovalOutcome::Denied
        };
        let target = if granted {
            TaskStatus::Queued
        } else {
            TaskStatus::NeedsHumanCheck
        };
        if decision == ApprovalDecision::AlreadyDecided {
            // The approval already carries this decision. If the Task transition committed too,
            // the retry is a no-op; if it never committed the Task is still `WaitingApproval`
            // and the transition is applied now. Any other state disagrees with the record.
            let task = self.tasks.get(task_id).await?;
            if task.status == target {
                self.tokens
                    .lock()
                    .expect("token manager lock")
                    .apply_task_status(task_id, target);
                return Ok(outcome);
            }
            if task.status != TaskStatus::WaitingApproval {
                return Err(ApprovalError::Storage(StorageError::Conflict {
                    resource: format!(
                        "task {} is {} but approval {} was already {}",
                        task_id,
                        task.status,
                        approval_id,
                        if granted { "granted" } else { "denied" }
                    ),
                }));
            }
        }
        self.tokens
            .lock()
            .expect("token manager lock")
            .apply_task_status(task_id, TaskStatus::WaitingApproval);
        self.tasks
            .commit_transition(TaskTransition {
                task_id: task_id.clone(),
                from: TaskStatus::WaitingApproval,
                to: target,
                event_kind: "approval_resolved".to_string(),
                event_payload: format!(
                    r#"{{"approval_id":"{}","granted":{granted}}}"#,
                    approval_id.as_str()
                ),
                outbox_event_id: format!("approval-resolved-{}", approval_id.as_str()),
                outbox_topic: "task.approval".to_string(),
                timestamp_millis: now_millis,
            })
            .await
            .map_err(ApprovalError::Storage)?;
        self.tokens
            .lock()
            .expect("token manager lock")
            .apply_task_status(task_id, target);
        Ok(outcome)
    }
}

/// Snapshot validator driven by the Worktree-state Port.
#[derive(Debug)]
pub struct SnapshotValidator<P> {
    worktree: P,
}

impl<P: WorktreeStatePort + Send + Sync> SnapshotValidator<P> {
    /// Creates a validator over the supplied Port.
    pub fn new(worktree: P) -> Self {
        Self { worktree }
    }
}

#[async_trait::async_trait]
impl<P: WorktreeStatePort + Send + Sync> WorktreeStateValidator for SnapshotValidator<P> {
    async fn validate(
        &self,
        expected: &WorktreeSnapshot,
        workdir: String,
    ) -> Result<WorktreeValidation, StorageError> {
        let current = self.worktree.snapshot(workdir).await?;
        Ok(if *expected == current {
            WorktreeValidation::Match
        } else {
            WorktreeValidation::Mismatch
        })
    }
}

impl<A, T, L, W, O> ApprovalResume<A, T, L, W, O>
where
    A: ApprovalRepository + Send + Sync,
    T: TaskRepository + Send + Sync,
    L: ResourceLockRepository + Send + Sync,
    W: WorktreeStateValidator + Send + Sync,
    O: OperationRepository + Send + Sync,
{
    /// Creates the resume entry with its durable repositories and the in-process token manager.
    pub fn new(
        approvals: A,
        tasks: T,
        locks: ResourceArbiter<L>,
        worktree: W,
        operations: O,
        tokens: Arc<Mutex<ScopedTokenManager>>,
    ) -> Self {
        Self {
            approvals,
            tasks,
            locks,
            worktree,
            operations,
            tokens,
        }
    }

    /// Runs the fail-closed resume sequence for a granted Task.
    ///
    /// Order: cancellation -> Task `Running` -> approval granted for this Task and matching
    /// the approved snapshot -> all locks -> Worktree snapshot -> one fused transaction that
    /// issues and consumes the ticket and moves the Operation `Pending -> Executing`. Drift
    /// moves the Task to `NeedsHumanCheck` and releases the locks it just took; every other
    /// failure leaves the Task untouched and no ticket exists. Nothing in this method calls an
    /// external tool; the caller may only do so after [`ResumeOutcome::Executing`].
    ///
    /// Lock ownership (spec §10.3 steps 7-8, 12): a spec-conformant Scheduler re-acquires the
    /// Task's Attempt locks before the Task becomes `Running`. When the Attempt already holds exactly
    /// the requested keys, that is confirmed ownership and the idempotent same-owner
    /// acquisition only refreshes the TTL; acquisition inside this method is the Scheduler's
    /// step 7/8 entry point when it has not acquired them yet. Leases outside the requested
    /// set, or none requested but some held, are refused without touching anything.
    ///
    /// Lease lifecycle: after ownership confirmation this method owns the Attempt's leases for
    /// the rest of the call (including leases the Scheduler acquired in step 7) and releases
    /// them on every non-`Executing` outcome, because the Task will not execute; when
    /// `begin_execution` fails the Task stays `Running` without leases and the Watchdog
    /// closes it. Only `Executing` leaves the leases held.
    pub async fn resume(&self, request: ResumeRequest) -> Result<ResumeOutcome, ApprovalError> {
        if request.cancellation.is_cancelled() {
            return Ok(ResumeOutcome::Cancelled);
        }
        let task_id = request.execution.operation.task_id.clone();
        let attempt_id = request.execution.operation.attempt_id.clone();
        let Some(_serialized) = task_guard_wait(&task_id, &request.cancellation).await else {
            return Ok(ResumeOutcome::Cancelled);
        };
        if request.cancellation.is_cancelled() {
            return Ok(ResumeOutcome::Cancelled);
        }
        let task = self.tasks.get(&task_id).await?;
        if task.status != TaskStatus::Running {
            return Ok(ResumeOutcome::TaskNotRunning {
                status: task.status,
            });
        }
        let approval = self.approvals.get(&request.approval_id).await?;
        if approval.task_id != task_id {
            return Err(ApprovalError::HashMismatch {
                approval_id: request.approval_id.to_string(),
            });
        }
        if approval.status != "approved" {
            return Ok(ResumeOutcome::ApprovalNotGranted {
                approval_id: request.approval_id.to_string(),
            });
        }
        // The persisted approval, not the caller's struct, defines the approved snapshot.
        if approval.snapshot_hash != request.expected_snapshot.state_hash
            || approval.worktree_head != request.expected_snapshot.head
            || request.workdir != request.execution.workdir
        {
            return Err(ApprovalError::HashMismatch {
                approval_id: request.approval_id.to_string(),
            });
        }
        // Confirm ownership: every unexpired lease the Task holds must be part of this request.
        let held = self
            .locks
            .held_keys(&task_id, &attempt_id, request.execution.timestamp_millis)
            .await?;
        let mut requested = request.resource_keys.clone();
        requested.sort();
        requested.dedup();
        if let Some(key) = held
            .iter()
            .find(|key| requested.binary_search(key).is_err())
        {
            return Ok(ResumeOutcome::TaskHoldsResources { key: key.clone() });
        }
        let acquired = self
            .locks
            .acquire_with_wait(
                task_id.clone(),
                attempt_id.clone(),
                request.resource_keys,
                request.execution.timestamp_millis,
                request.lock_wait_timeout_millis,
                request.cancellation.clone(),
            )
            .await;
        match acquired {
            Ok(()) => {}
            Err(LockError::Cancelled { .. }) => return Ok(ResumeOutcome::Cancelled),
            Err(LockError::Conflict { key, owner }) => {
                return Ok(ResumeOutcome::LockConflict { key, owner });
            }
            Err(LockError::Timeout { millis, .. }) => {
                return Ok(ResumeOutcome::LockTimeout { millis });
            }
            Err(other) => return Err(ApprovalError::Lock(other)),
        }
        if request.cancellation.is_cancelled() {
            self.release_quietly(&task_id, &attempt_id).await;
            return Ok(ResumeOutcome::Cancelled);
        }
        let validation = self
            .worktree
            .validate(&request.expected_snapshot, request.workdir)
            .await;
        let drift = match validation {
            Ok(WorktreeValidation::Match) => None,
            Ok(WorktreeValidation::Mismatch) => Some("worktree snapshot drifted".to_string()),
            Err(_) => Some("worktree state could not be confirmed".to_string()),
        };
        if let Some(reason) = drift {
            let committed = self
                .tasks
                .commit_transition(TaskTransition {
                    task_id: task_id.clone(),
                    from: TaskStatus::Running,
                    to: TaskStatus::NeedsHumanCheck,
                    event_kind: "approval_resume_rejected".to_string(),
                    event_payload: format!(
                        r#"{{"approval_id":"{}","reason":"{reason}"}}"#,
                        request.approval_id.as_str()
                    ),
                    outbox_event_id: format!(
                        "approval-resume-rejected-{}",
                        request.approval_id.as_str()
                    ),
                    outbox_topic: "task.approval".to_string(),
                    timestamp_millis: request.execution.timestamp_millis,
                })
                .await;
            if let Err(storage_error) = committed {
                // Never leak the locks until their TTL when the transition could not commit.
                self.release_quietly(&task_id, &attempt_id).await;
                return Err(ApprovalError::Storage(storage_error));
            }
            self.tokens
                .lock()
                .expect("token manager lock")
                .apply_task_status(&task_id, TaskStatus::NeedsHumanCheck);
            // The transition is already committed; a release failure is logged, never used to
            // hide the recorded outcome.
            self.release_quietly(&task_id, &attempt_id).await;
            return Ok(ResumeOutcome::NeedsHumanCheck { reason });
        }
        if request.cancellation.is_cancelled() {
            self.release_quietly(&task_id, &attempt_id).await;
            return Ok(ResumeOutcome::Cancelled);
        }
        match self.operations.begin_execution(request.execution).await {
            Ok(()) => Ok(ResumeOutcome::Executing),
            Err(error) => {
                // The original refusal is the security-relevant result; a release failure is
                // logged, never used to mask it.
                self.release_quietly(&task_id, &attempt_id).await;
                Err(ApprovalError::Storage(error))
            }
        }
    }

    /// Releases every lock owned by the Task's Attempt, logging (not propagating) a failure.
    ///
    /// Used on failure paths where another error already carries the outcome; the lease TTL is
    /// the backstop if the release itself could not be persisted.
    async fn release_quietly(&self, task_id: &TaskId, attempt_id: &AttemptId) {
        if let Err(release_error) = self.locks.release_all(task_id, attempt_id).await {
            error!(
                task_id = %task_id,
                error = %release_error,
                "failed to release resource locks on an approval resume failure path"
            );
        }
    }
}

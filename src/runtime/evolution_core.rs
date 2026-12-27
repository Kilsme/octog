// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Core controlled evolution: a core change applied, gated and committed inside a Runtime-owned
//! Worktree, then handed to a human (RFC 0268 sections 4 and 5).
//!
//! Pipeline: `worktree -> HEAD == stable_commit -> patch -> path policy -> gates -> path
//! policy again -> content digest unchanged -> one commit -> approval`. Every status change is one conditional
//! `record_status` with its audit event; a pipeline outcome never changes the tier. `Applied`
//! means "approved and gated": the commit lives on `evolution/<request_id>` and nothing here
//! can merge, push or write the source checkout.
//!
//! # Approval is the resumed Turn
//!
//! The request is bound to the Task and Attempt that proposed it ([`CoreApprovalBinding`]).
//! `run` suspends that Task through the existing `ApprovalControl` (`Running ->
//! WaitingApproval`, locks released) and the human decision goes through the same gate
//! (`WaitingApproval -> Queued` on a grant, `-> NeedsHumanCheck` on a rejection). The
//! scheduler then re-queues the Task exactly as for any approval (`Queued -> Running`,
//! re-acquiring the locks), and the resumed Turn calls [`CorePipeline::decide`] a second
//! time. `decide` never moves the Task onto `Running`: the resumed call requires the Task
//! to be `Running` and to hold the configured resources, and ends in `Running -> Completed`
//! after `Applied` or
//! `Running -> NeedsHumanCheck` on drift (legal edges of spec §8.2).
//!
//! # Order of a grant
//!
//! Locks are confirmed, the Worktree snapshot and the commit's first parent are validated,
//! then `Validating -> Applied` is recorded, and only then is the one-shot ticket consumed.
//! Nothing executes after the approval, so no external side effect follows the ticket; the
//! ticket is still consumed because the existing API couples it with an Operation row, which
//! is completed `Succeeded` right away.
//!
//! # Crash recovery
//!
//! | Restart finds | Meaning | Human action |
//! |---|---|---|
//! | `Validating`, no `HumanDecided` row, no running pipeline | a gate or the commit may not have completed; the Worktree may hold an applied patch | inspect the Worktree; nothing was approved |
//! | `Validating`, Task `WaitingApproval`, an `evolution-<request_id>` approval exists | the approval was committed but the `AwaitingApproval` write did not | re-run `run`: it adopts the existing approval instead of issuing a second one |
//! | `AwaitingApproval` | the commit exists, no decision recorded | decide through the approval path |
//! | `Validating` after `HumanDecided { granted: true, commit }`, Task `WaitingApproval` | the gate committed the decision but the Task transition did not | re-run `decide`: it calls the gate again, which applies the transition |
//! | `Validating` after `HumanDecided { granted: true, commit }`, Task `Running` with locks | the resumed Turn was interrupted before `Applied` | re-run the Task; `decide` resumes from the decision row, whether or not the approval row still exists (startup prunes approvals of Tasks no longer waiting) |
//! | `Applied`, approval `approved` (not `consumed`) | the ticket step did not complete | re-run `decide`: it only finishes the ticket step; the approval row is not needed once the Operation exists |
//! | `Applied`, approval gone, no Operation | the ticket step cannot be replayed | nothing executes after approval, so nothing is pending: `decide` completes the Task when it is `Running`, otherwise the Task is left to the scheduler |
//! | `Applied`, Operation `Executing` | completion did not commit | recovery marks it `Unknown`; confirm nothing executed and close it |
//! | `Applied`, Task `NeedsHumanCheck` after `evolution_applied_ticket_failed` | the ticket step failed and the Task was taken off `Running` | confirm the applied commit on `evolution/<request_id>`; nothing else is pending |
//! | `NeedsHumanCheck { gate cleanup unresolved }` | a gate was stopped but its process tree may still run | confirm no gate process is left before inspecting or removing the Worktree |
//!
//! # Discarding the patch
//!
//! A request refused by the path policy or a gate leaves a clean Worktree at the stable
//! commit so the retention cleanup can run; the audit detail names the gate or the policy
//! category that refused it (a path only when it is a safe repository-relative one). When the
//! discard itself fails the outcome says so and the Worktree is kept for inspection. The
//! patch is the caller's input (`run` takes it by argument), never stored state. Human
//! rejection and drift keep the Worktree as it is for inspection.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::contracts::errors::{ApprovalError, StorageError};
use crate::contracts::evolution::{
    EvolutionAuditEvent, EvolutionRecord, EvolutionRepository, EvolutionStatus, EvolutionTarget,
    EvolutionTier, RequestId,
};
use crate::contracts::evolution_core::{
    CORE_OPERATION_TOOL, CoreGate, CoreWorktreeError, CoreWorktreePort, GateError, GateResult,
    GateRunner, PathPolicyVerdict, check_path_policy,
};
use crate::contracts::models::{ApprovalId, AttemptId, OperationId, TaskId, TaskStatus};
use crate::contracts::ports::{
    ApprovalRecord, ApprovalRepository, OperationCompletion, OperationExecutionRequest,
    OperationOutcome, OperationRecord, OperationRepository, ResourceLockRepository, TaskRepository,
    TaskTransition, WorktreeSnapshot, WorktreeStatePort, WorktreeStateValidator,
    WorktreeValidation,
};
use crate::kernel::scoped_token::ScopedTokenManager;
use crate::runtime::approval_control::{ApprovalControl, ApprovalRequest, SnapshotValidator};
use crate::runtime::evolution_skill::Clock;
use crate::runtime::resource_lock::{ResourceArbiter, ResourceLockPolicy};

/// Gate name of Worktree creation and the stable-commit check.
pub const CORE_WORKTREE_GATE: &str = "core_worktree";
/// Gate name of patch application and the path policy.
pub const CORE_PATCH_GATE: &str = "core_patch";
/// Gate name of the single patch commit, including the path policy recheck before it.
pub const CORE_COMMIT_GATE: &str = "core_commit";
/// Gate name of the audited restart that follows a tier escalation.
pub const CORE_ESCALATION_GATE: &str = "core_escalation";

/// Sanitized counters of the Core pipeline: evolution requests and Core gate failures (RFC 0268
/// section 6). Skill and Tool are not wired to these counters.
///
/// Labels are the tier, the status and the gate name only; no request id, path or reason ever
/// becomes a label. `evolution_requests_total{tier,status}` counts every transition into a
/// final status (`Applied`, `Rejected`, `RolledBack`, `NeedsHumanCheck`, `Failed`), not
/// requests: one request may be counted twice, for example `Applied` and later
/// `NeedsHumanCheck` from a cleanup that finds uncommitted content.
/// `evolution_gate_failures_total{gate}` counts the four cargo gates that failed or timed out.
#[derive(Debug, Default)]
pub struct EvolutionMetrics {
    requests: Mutex<BTreeMap<(&'static str, &'static str), u64>>,
    gate_failures: Mutex<BTreeMap<&'static str, u64>>,
}

impl EvolutionMetrics {
    fn record_terminal(&self, tier: EvolutionTier, status: EvolutionStatus) {
        let mut requests = self.requests.lock().expect("evolution request metrics");
        *requests
            .entry((tier.as_str(), status.as_str()))
            .or_default() += 1;
    }

    fn record_gate_failure(&self, gate: &'static str) {
        let mut failures = self.gate_failures.lock().expect("evolution gate metrics");
        *failures.entry(gate).or_default() += 1;
    }

    /// Exports only tier, status and gate labels with integer counters, lowercased.
    pub fn export(&self) -> String {
        let requests = self.requests.lock().expect("evolution request metrics");
        let mut lines = requests
            .iter()
            .map(|((tier, status), count)| {
                format!(
                    "evolution_requests_total{{tier=\"{}\",status=\"{}\"}} {count}",
                    tier.to_ascii_lowercase(),
                    status.to_ascii_lowercase()
                )
            })
            .collect::<Vec<_>>();
        let failures = self.gate_failures.lock().expect("evolution gate metrics");
        lines.extend(failures.iter().map(|(gate, count)| {
            format!("evolution_gate_failures_total{{gate=\"{gate}\"}} {count}")
        }));
        lines.join("\n")
    }
}

/// Whether `status` is a final state after which the Worktree may be cleaned up.
fn is_final(status: EvolutionStatus) -> bool {
    matches!(
        status,
        EvolutionStatus::Applied
            | EvolutionStatus::Rejected
            | EvolutionStatus::RolledBack
            | EvolutionStatus::NeedsHumanCheck
            | EvolutionStatus::Failed
    )
}

/// Validated `evolution.core` policy of one pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorePolicy {
    allowed_paths: Vec<String>,
    gate_timeout_millis: u64,
    worktree_retention_millis: u64,
}

/// Why an [`CorePolicy`] is invalid.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CorePolicyError {
    /// `allowed_paths` must contain at least one prefix.
    #[error("allowed_paths must not be empty")]
    EmptyAllowedPaths,
    /// The indexed entry is blank, absolute or contains `..`.
    #[error("allowed_paths entry {0} is malformed")]
    MalformedPrefix(usize),
    /// The indexed entry covers a Supervisor path (RFC 0268 section 4).
    #[error("allowed_paths entry {0} covers a forbidden Supervisor path")]
    ForbiddenPrefix(usize),
}

impl CorePolicy {
    /// Validates the policy: prefixes are repository-relative, non-empty and never cover a
    /// Supervisor path.
    pub fn new(
        allowed_paths: Vec<String>,
        gate_timeout_millis: u64,
        worktree_retention_millis: u64,
    ) -> Result<Self, CorePolicyError> {
        if allowed_paths.is_empty() {
            return Err(CorePolicyError::EmptyAllowedPaths);
        }
        for (index, prefix) in allowed_paths.iter().enumerate() {
            match check_path_policy(prefix, &[]) {
                PathPolicyVerdict::Malformed => {
                    return Err(CorePolicyError::MalformedPrefix(index));
                }
                PathPolicyVerdict::Forbidden => {
                    return Err(CorePolicyError::ForbiddenPrefix(index));
                }
                PathPolicyVerdict::NotAllowed | PathPolicyVerdict::Allowed => {}
            }
            if prefix.trim() != prefix {
                return Err(CorePolicyError::MalformedPrefix(index));
            }
        }
        Ok(Self {
            allowed_paths,
            gate_timeout_millis,
            worktree_retention_millis,
        })
    }

    /// Repository-relative prefixes a patch may touch.
    pub fn allowed_paths(&self) -> &[String] {
        &self.allowed_paths
    }

    /// Budget of each gate.
    pub const fn gate_timeout_millis(&self) -> u64 {
        self.gate_timeout_millis
    }

    /// How long a final Worktree is kept before cleanup.
    pub const fn worktree_retention_millis(&self) -> u64 {
        self.worktree_retention_millis
    }
}

/// The Task, Attempt and Session a Core approval is bound to.
///
/// The Task must be `Running` when the approval is requested and again when the scheduler
/// resumes it into [`CorePipeline::decide`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreApprovalBinding {
    /// Task that proposed the change.
    pub task_id: TaskId,
    /// Attempt the approval is recorded for.
    pub attempt_id: AttemptId,
    /// Session of the attempt; the ticket is bound to it.
    pub session_id: String,
}

/// Terminal or suspending result of one Core step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreOutcome {
    /// The patch is committed on `evolution/<request_id>` and waits for a human.
    AwaitingApproval {
        /// Approval record id.
        approval_id: String,
        /// The patch commit the approval is bound to.
        commit: String,
        /// Real path of the Worktree.
        worktree: PathBuf,
    },
    /// The resume did not complete; the request stays resumable through `decide`.
    ResumePending {
        /// Sanitized reason, for example a cancellation.
        reason: String,
    },
    /// Approved and gated; `commit` is on `evolution/<request_id>`, never merged.
    Applied {
        /// The approved patch commit.
        commit: String,
    },
    /// Refused by validation, the path policy, a gate or a human.
    Rejected {
        /// Sanitized reason naming the gate or path that refused.
        reason: String,
    },
    /// A human must inspect the Worktree, which is preserved.
    NeedsHumanCheck {
        /// Sanitized reason.
        reason: String,
    },
    /// A step failed.
    Failed {
        /// Sanitized reason.
        reason: String,
    },
    /// Cancelled at a checkpoint; recorded as `Failed` with reason `cancelled`.
    Cancelled,
}

/// Failures of the Core pipeline that are not request outcomes.
#[derive(Debug, thiserror::Error)]
pub enum EvolutionCoreError {
    /// A ledger, Task or Operation write failed; the stored status is authoritative.
    #[error("storage: {0}")]
    Storage(#[from] StorageError),
    /// The approval runtime refused a step.
    #[error("approval: {0}")]
    Approval(#[from] ApprovalError),
    /// A Worktree step failed.
    #[error("core worktree: {0}")]
    Worktree(#[from] CoreWorktreeError),
    /// The request is not a Core `CorePatch` request.
    #[error("request is not a Core core patch request")]
    NotCoreRequest,
    /// No `AwaitingApproval` audit event names an approval.
    #[error("no approval recorded for the request")]
    MissingApproval,
    /// The supplied binding does not match the recorded approval, or the Worktree no
    /// longer matches the snapshot that approval recorded.
    #[error("approval binding does not match the recorded approval")]
    BindingMismatch,
    /// The binding's Session is not the Session of the Attempt it names.
    ///
    /// Checked before `Applied` is recorded, so a wrong Session leaves the request
    /// `Validating` and the Task `Running`; the ticket step repeats the check.
    #[error("the binding's session is not the attempt's session")]
    SessionMismatch,
    /// The bound Task is not `Running` under the scheduler.
    ///
    /// Only the scheduler moves a Task onto `Running` (`Queued -> Running`, after re-acquiring
    /// the Task's declared resources). A Task left `Running` without its locks (lease TTL or a
    /// failed Turn) is handled by the scheduler's own recovery, never here.
    #[error("the bound task is {status}, not running under the scheduler")]
    TaskNotRunning {
        /// Status found in the ledger.
        status: TaskStatus,
    },
    /// The bound Task does not hold one of the configured resources.
    ///
    /// Leases expire; the scheduler re-acquires them when it resumes the Task. This pipeline
    /// never re-acquires or releases a lock on behalf of a `Running` Task before `Applied`.
    #[error("the bound task does not hold resource {key}")]
    LockNotHeld {
        /// Resource key that is missing or expired.
        key: String,
    },
    /// This pipeline only escalates; the request already is Core.
    #[error("request is already {current:?}; this pipeline exposes no de-escalation")]
    TierChangeRefused {
        /// Current tier of the request.
        current: EvolutionTier,
    },
}

/// Result of the retention cleanup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanupOutcome {
    /// Worktree and branch were removed.
    Removed,
    /// No Worktree or branch exists for the request.
    Absent,
    /// Nothing was removed; the request is unchanged or now `NeedsHumanCheck`.
    Retained {
        /// Sanitized reason.
        reason: String,
    },
}

/// One path the policy refused.
///
/// A malformed path is never recorded: the audit detail carries its category only. The
/// path is kept when it is a well-formed repository-relative one, which is what the policy
/// checked and what an operator can look up.
struct PolicyViolation {
    kind: &'static str,
    path: String,
}

impl PolicyViolation {
    /// `true` when the path must not be recorded at all.
    fn raw_path(&self) -> bool {
        check_path_policy(&self.path, &[]) == PathPolicyVerdict::Malformed
    }

    fn reason(&self) -> String {
        if self.path.is_empty() || self.raw_path() {
            self.kind.to_string()
        } else {
            format!("{}: {}", self.kind, self.path)
        }
    }

    /// The post-gate reason: the policy category and, only for a safe relative path, the
    /// path.
    fn after_gates_reason(&self) -> String {
        if self.path.is_empty() || self.raw_path() {
            format!("path policy violated after gates: {}", self.category())
        } else {
            format!("path policy violated after gates: {}", self.path)
        }
    }

    /// The category only; never a raw malformed path.
    fn category(&self) -> &'static str {
        self.kind
    }
}

/// Outcome suffix when the Worktree could not be restored after a refusal.
const DISCARD_FAILED_SUFFIX: &str = " (worktree cleanup failed; inspect the retained worktree)";

/// Runs Core core patch requests.
pub struct CorePipeline<A, T, L, W, O> {
    repository: Arc<dyn EvolutionRepository>,
    worktree: Arc<dyn CoreWorktreePort>,
    gates: Arc<dyn GateRunner>,
    policy: CorePolicy,
    resource_keys: Vec<String>,
    approvals: A,
    tasks: T,
    state: W,
    operations: O,
    tokens: Arc<Mutex<ScopedTokenManager>>,
    gate: ApprovalControl<A, T>,
    locks: ResourceArbiter<L>,
    clock: Clock,
    metrics: Arc<EvolutionMetrics>,
}

impl<A, T, L, W, O> std::fmt::Debug for CorePipeline<A, T, L, W, O> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CorePipeline")
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl<A, T, L, W, O> CorePipeline<A, T, L, W, O>
where
    A: ApprovalRepository + Clone + Send + Sync + 'static,
    T: TaskRepository + Clone + Send + Sync + 'static,
    L: ResourceLockRepository + Send + Sync + 'static,
    W: WorktreeStatePort + Clone + Send + Sync + 'static,
    O: OperationRepository + Send + Sync + 'static,
{
    /// Builds the pipeline over the evolution ledger, the Worktree and gate Ports, the
    /// approval stack and the shared token manager.
    ///
    /// The token manager passed here is private to this pipeline (the composition root
    /// creates one; no engine token manager is assembled yet). `apply_task_status(Completed)`
    /// after `Applied` therefore revokes nothing in production and is not a token-enforcement
    /// point; it becomes one only once the engines read the same manager.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        repository: Arc<dyn EvolutionRepository>,
        worktree: Arc<dyn CoreWorktreePort>,
        gates: Arc<dyn GateRunner>,
        policy: CorePolicy,
        resource_keys: Vec<String>,
        approvals: A,
        tasks: T,
        locks: L,
        state: W,
        operations: O,
        tokens: Arc<Mutex<ScopedTokenManager>>,
        clock: Clock,
    ) -> Self {
        Self {
            repository,
            worktree,
            gates,
            policy,
            resource_keys,
            gate: ApprovalControl::new(approvals.clone(), tasks.clone(), tokens.clone()),
            locks: ResourceArbiter::new(locks, ResourceLockPolicy::default()),
            approvals,
            tasks,
            state,
            operations,
            tokens,
            clock,
            metrics: Arc::new(EvolutionMetrics::default()),
        }
    }

    /// Sanitized request and gate counters of this pipeline (RFC 0268 section 6).
    pub fn metrics(&self) -> &Arc<EvolutionMetrics> {
        &self.metrics
    }

    /// Runs one `Requested` Core request up to `AwaitingApproval`.
    pub async fn run(
        &self,
        request_id: &RequestId,
        patch: &[u8],
        binding: &CoreApprovalBinding,
        cancellation: &CancellationToken,
    ) -> Result<CoreOutcome, EvolutionCoreError> {
        let record = self.repository.get(request_id).await?;
        let (declared, stable_commit) =
            match (&record.request.target, &record.request.stable_commit) {
                (EvolutionTarget::CorePatch { paths }, Some(commit))
                    if record.request.tier == EvolutionTier::Core =>
                {
                    (paths.clone(), commit.clone())
                }
                _ => return Err(EvolutionCoreError::NotCoreRequest),
            };
        if cancellation.is_cancelled() {
            return self
                .cancel(
                    request_id,
                    &record.request.target,
                    EvolutionStatus::Requested,
                )
                .await;
        }
        if record.status == EvolutionStatus::Validating {
            // Only one `Validating` state is resumable here: the approval was committed and
            // the `AwaitingApproval` write was not. Any other interrupted run is left to a
            // human (the Worktree may hold a partial patch).
            return self
                .adopt_committed_approval(request_id, &record.request.target, binding, &record)
                .await;
        }
        self.record(
            request_id,
            &record.request.target,
            EvolutionStatus::Requested,
            EvolutionStatus::Validating,
            EvolutionAuditEvent::ValidationStarted {
                gate: Some(CORE_WORKTREE_GATE.to_string()),
            },
        )
        .await?;

        let worktree = match self.worktree.create(request_id.as_str(), &stable_commit) {
            Ok(path) => path,
            Err(CoreWorktreeError::AlreadyExists) => {
                return self
                    .reject(
                        request_id,
                        &record.request.target,
                        CORE_WORKTREE_GATE,
                        CoreWorktreeError::AlreadyExists.audit_reason(),
                    )
                    .await;
            }
            Err(error) => {
                return self
                    .fail(request_id, &record.request.target, error.audit_reason())
                    .await;
            }
        };
        match self.worktree.head(&worktree) {
            Ok(head) if head == stable_commit => {}
            Ok(_) => {
                return self
                    .needs_human_check(
                        request_id,
                        &record.request.target,
                        "worktree head is not the stable commit",
                    )
                    .await;
            }
            Err(error) => {
                return self
                    .fail(request_id, &record.request.target, error.audit_reason())
                    .await;
            }
        }
        self.finished(
            request_id,
            &record.request.target,
            CORE_WORKTREE_GATE,
            true,
            None,
        )
        .await?;

        if cancellation.is_cancelled() {
            return self
                .cancel(
                    request_id,
                    &record.request.target,
                    EvolutionStatus::Validating,
                )
                .await;
        }
        self.started(request_id, &record.request.target, CORE_PATCH_GATE)
            .await?;
        if let Err(error) = self.worktree.apply_patch(&worktree, patch) {
            return match error {
                CoreWorktreeError::PatchRejected => {
                    self.reject(
                        request_id,
                        &record.request.target,
                        CORE_PATCH_GATE,
                        "patch does not apply",
                    )
                    .await
                }
                CoreWorktreeError::NotClean => {
                    // The adapter touched nothing: a dirty Worktree is refused before Git
                    // runs, so the pre-existing edit is kept.
                    self.reject(
                        request_id,
                        &record.request.target,
                        CORE_PATCH_GATE,
                        "worktree not clean before apply",
                    )
                    .await
                }
                CoreWorktreeError::CleanupUnresolved => {
                    self.needs_human_check(
                        request_id,
                        &record.request.target,
                        "worktree cleanup unresolved",
                    )
                    .await
                }
                other => {
                    self.fail(request_id, &record.request.target, other.audit_reason())
                        .await
                }
            };
        }
        let touched = match self.worktree.changed_paths(&worktree) {
            Ok(paths) => paths,
            Err(error) => {
                return self
                    .fail(request_id, &record.request.target, error.audit_reason())
                    .await;
            }
        };
        if let Some(violation) = policy_violation(&declared, &touched, self.policy.allowed_paths())
        {
            return self
                .refuse_and_discard(
                    request_id,
                    &record.request.target,
                    CORE_PATCH_GATE,
                    violation.reason(),
                    &worktree,
                )
                .await;
        }
        self.finished(
            request_id,
            &record.request.target,
            CORE_PATCH_GATE,
            true,
            None,
        )
        .await?;
        // What the gates will run: every tracked and untracked non-ignored file. The same
        // digest after every gate proves the tree the next gate (and the commit) sees is
        // the tree the patch produced.
        let gated_digest = match self.worktree.content_digest(&worktree) {
            Ok(digest) => digest,
            Err(error) => {
                return self
                    .fail(request_id, &record.request.target, error.audit_reason())
                    .await;
            }
        };

        for gate in CoreGate::ALL {
            if cancellation.is_cancelled() {
                return self
                    .cancel_and_discard(request_id, &record.request.target, &worktree)
                    .await;
            }
            self.started(request_id, &record.request.target, gate.name())
                .await?;
            let passed = match self
                .gates
                .run(
                    gate,
                    &worktree,
                    self.policy.gate_timeout_millis,
                    cancellation.clone(),
                )
                .await
            {
                Ok(passed) => passed,
                Err(GateError::Timeout { .. }) => {
                    self.metrics.record_gate_failure(gate.name());
                    return self
                        .refuse_and_discard(
                            request_id,
                            &record.request.target,
                            gate.name(),
                            "gate timed out",
                            &worktree,
                        )
                        .await;
                }
                Err(GateError::Spawn { .. }) => {
                    self.metrics.record_gate_failure(gate.name());
                    return self
                        .refuse_and_discard(
                            request_id,
                            &record.request.target,
                            gate.name(),
                            "gate could not run",
                            &worktree,
                        )
                        .await;
                }
                Err(GateError::Cancelled { .. }) => {
                    return self
                        .cancel_and_discard(request_id, &record.request.target, &worktree)
                        .await;
                }
                Err(GateError::CleanupUnresolved { gate }) => {
                    self.metrics.record_gate_failure(gate.name());
                    // Grandchildren may still hold the Worktree: nothing is discarded.
                    return self
                        .needs_human_check(
                            request_id,
                            &record.request.target,
                            "gate cleanup unresolved",
                        )
                        .await;
                }
            };
            // Bind this gate's result to the candidate that will be committed: the tree
            // after the gate must be the tree before it, whatever the gate left behind.
            // A gate that changes a file and restores it inside its own run is invisible
            // to any before/after comparison (RFC 0268, gate-input integrity).
            match self.worktree.content_digest(&worktree) {
                Ok(digest) if digest == gated_digest => {}
                Ok(_) => {
                    self.metrics.record_gate_failure(gate.name());
                    return self
                        .refuse_and_discard(
                            request_id,
                            &record.request.target,
                            gate.name(),
                            format!("worktree changed during gate {}", gate.name()),
                            &worktree,
                        )
                        .await;
                }
                Err(error) => {
                    // A known gate failure keeps its named rejection (audit row, metric,
                    // discard) even when the digest cannot be read; only a pass requires
                    // the digest to match.
                    if matches!(passed, GateResult::Failed) {
                        self.metrics.record_gate_failure(gate.name());
                        return self
                            .refuse_and_discard(
                                request_id,
                                &record.request.target,
                                gate.name(),
                                "gate failed",
                                &worktree,
                            )
                            .await;
                    }
                    return self
                        .fail(request_id, &record.request.target, error.audit_reason())
                        .await;
                }
            }
            match passed {
                GateResult::Passed => {
                    self.finished(request_id, &record.request.target, gate.name(), true, None)
                        .await?;
                }
                GateResult::Failed => {
                    self.metrics.record_gate_failure(gate.name());
                    return self
                        .refuse_and_discard(
                            request_id,
                            &record.request.target,
                            gate.name(),
                            "gate failed",
                            &worktree,
                        )
                        .await;
                }
            }
        }

        // The gates ran the patch's own code with the Worktree writable and the commit
        // stages everything. Two separate controls run before a commit exists: the policy
        // is rechecked on the paths as they are now, and the same bytes must be on disk as
        // before the gates.
        if cancellation.is_cancelled() {
            return self
                .cancel_and_discard(request_id, &record.request.target, &worktree)
                .await;
        }
        self.started(request_id, &record.request.target, CORE_COMMIT_GATE)
            .await?;
        let touched = match self.worktree.changed_paths(&worktree) {
            Ok(paths) => paths,
            Err(error) => {
                return self
                    .fail(request_id, &record.request.target, error.audit_reason())
                    .await;
            }
        };
        if let Some(violation) = policy_violation(&declared, &touched, self.policy.allowed_paths())
        {
            return self
                .refuse_and_discard(
                    request_id,
                    &record.request.target,
                    CORE_COMMIT_GATE,
                    violation.after_gates_reason(),
                    &worktree,
                )
                .await;
        }
        let after_gates = match self.worktree.content_digest(&worktree) {
            Ok(digest) => digest,
            Err(error) => {
                return self
                    .fail(request_id, &record.request.target, error.audit_reason())
                    .await;
            }
        };
        if after_gates != gated_digest {
            // Every path is allowed, but the bytes differ from what the gates ran: the
            // tree that would be committed is not the tree that was gated.
            return self
                .refuse_and_discard(
                    request_id,
                    &record.request.target,
                    CORE_COMMIT_GATE,
                    "worktree changed during gates",
                    &worktree,
                )
                .await;
        }
        if cancellation.is_cancelled() {
            return self
                .cancel_and_discard(request_id, &record.request.target, &worktree)
                .await;
        }

        let commit = match self.worktree.commit_all(&worktree, request_id.as_str()) {
            Ok(commit) => commit,
            Err(_) => {
                // RFC 0268 section 4: a commit failure is `Failed` with `commit_failed`.
                return self
                    .record(
                        request_id,
                        &record.request.target,
                        EvolutionStatus::Validating,
                        EvolutionStatus::Failed,
                        EvolutionAuditEvent::ValidationFinished {
                            gate: Some(CORE_COMMIT_GATE.to_string()),
                            passed: false,
                            detail: Some("commit_failed".to_string()),
                        },
                    )
                    .await
                    .map(|()| CoreOutcome::Failed {
                        reason: "commit_failed".to_string(),
                    });
            }
        };
        match self.worktree.first_parent(&worktree, &commit) {
            Ok(Some(parent)) if parent == stable_commit => {}
            Ok(_) => {
                return self
                    .needs_human_check(
                        request_id,
                        &record.request.target,
                        "patch commit is not on the stable commit",
                    )
                    .await;
            }
            Err(error) => {
                return self
                    .fail(request_id, &record.request.target, error.audit_reason())
                    .await;
            }
        }
        self.finished(
            request_id,
            &record.request.target,
            CORE_COMMIT_GATE,
            true,
            None,
        )
        .await?;
        if cancellation.is_cancelled() {
            return self
                .cancel(
                    request_id,
                    &record.request.target,
                    EvolutionStatus::Validating,
                )
                .await;
        }

        // The approved snapshot must be the commit and nothing else. Whether the Worktree
        // is clean is read from the same status observation the hash comes from (untracked
        // files included): a separate pre-check could be raced by an edit before the
        // capture. A capture that cannot be read is `Failed`, never a stuck `Validating`.
        let workdir = worktree.to_string_lossy().to_string();
        let snapshot = match self.state.snapshot(workdir.clone()).await {
            Ok(snapshot) => snapshot,
            Err(_) => {
                return self
                    .fail(
                        request_id,
                        &record.request.target,
                        "worktree state unreadable",
                    )
                    .await;
            }
        };
        if !snapshot.clean {
            return self
                .needs_human_check(
                    request_id,
                    &record.request.target,
                    "worktree not clean after commit",
                )
                .await;
        }
        if snapshot.head != commit {
            return self
                .needs_human_check(
                    request_id,
                    &record.request.target,
                    "worktree head drifted before approval",
                )
                .await;
        }
        let approval_id = ApprovalId::new(approval_id(request_id));
        // A retry after `gate.request` committed but the `AwaitingApproval` write failed
        // adopts the approval instead of issuing a second one. The id is derived from the
        // request id and the record is verified against this binding and the snapshot.
        if !self
            .existing_approval(&approval_id, binding, &snapshot)
            .await?
        {
            self.gate
                .request(ApprovalRequest {
                    task_id: binding.task_id.clone(),
                    attempt_id: binding.attempt_id.clone(),
                    approval_id: approval_id.clone(),
                    worktree_head: commit.clone(),
                    snapshot_hash: snapshot.state_hash.clone(),
                    now_millis: self.now_millis(),
                    revoked_tokens: Vec::new(),
                })
                .await?;
        }
        self.record(
            request_id,
            &record.request.target,
            EvolutionStatus::Validating,
            EvolutionStatus::AwaitingApproval,
            EvolutionAuditEvent::AwaitingApproval {
                approval_id: approval_id.to_string(),
            },
        )
        .await?;
        Ok(CoreOutcome::AwaitingApproval {
            approval_id: approval_id.to_string(),
            commit,
            worktree,
        })
    }

    /// Finishes a `run` whose approval was committed but whose `AwaitingApproval` write was
    /// not: verifies the existing approval against this binding and records the reference.
    async fn adopt_committed_approval(
        &self,
        request_id: &RequestId,
        target: &EvolutionTarget,
        binding: &CoreApprovalBinding,
        record: &EvolutionRecord,
    ) -> Result<CoreOutcome, EvolutionCoreError> {
        // A durable decision is the resume point: adopting the approval would move the
        // request back to `AwaitingApproval`, and the next `decide` could not record the
        // `Validating` transition the resumed Turn needs. The retry must come through
        // `decide`.
        if self.recorded_decision(request_id).await?.is_some() {
            return Err(status_conflict(request_id, record.status));
        }
        let task = self.tasks.get(&binding.task_id).await?;
        if task.status != TaskStatus::WaitingApproval {
            return Err(status_conflict(request_id, record.status));
        }
        let approval_id = ApprovalId::new(approval_id(request_id));
        let approval = self.approvals.get(&approval_id).await?;
        if approval.task_id != binding.task_id || approval.attempt_id != binding.attempt_id {
            return Err(EvolutionCoreError::BindingMismatch);
        }
        let worktree = self.worktree.resolve(request_id.as_str())?;
        // The approval names a commit and a snapshot: both must still be what is on disk,
        // otherwise the reference would point at content nobody approved.
        let snapshot = self
            .state
            .snapshot(worktree.to_string_lossy().to_string())
            .await
            .map_err(|_| CoreWorktreeError::Git("snapshot"))?;
        if snapshot.head != approval.worktree_head || snapshot.state_hash != approval.snapshot_hash
        {
            return Err(EvolutionCoreError::BindingMismatch);
        }
        self.record(
            request_id,
            target,
            EvolutionStatus::Validating,
            EvolutionStatus::AwaitingApproval,
            EvolutionAuditEvent::AwaitingApproval {
                approval_id: approval_id.to_string(),
            },
        )
        .await?;
        Ok(CoreOutcome::AwaitingApproval {
            approval_id: approval_id.to_string(),
            commit: approval.worktree_head,
            worktree,
        })
    }

    /// Applies a human decision, or resumes a granted request from the resumed Turn.
    ///
    /// Two calls are expected for a grant. The first records the decision through the
    /// approval gate, which queues the Task, and returns [`CoreOutcome::ResumePending`]; the
    /// scheduler then resumes the Task. The second is the resumed Turn and requires the
    /// bound Task to be `Running` and to hold every configured resource (`TaskNotRunning` /
    /// `LockNotHeld` otherwise). A rejection is decided in one call.
    ///
    /// Enforcement points: the decision goes through the existing approval gate; the resume
    /// validates that the bound Task is `Running` and holds every configured resource, that
    /// the binding's Session is the Attempt's persisted Session, that the Worktree snapshot
    /// and the commit's first parent still match, and re-checks the locks right before
    /// `Applied` is recorded; `Applied` is recorded before the one-shot ticket is consumed.
    /// Drift leaves `NeedsHumanCheck` with the Worktree kept. Idempotent: an `Applied`
    /// request only finishes its ticket step and the Task transition.
    pub async fn decide(
        &self,
        request_id: &RequestId,
        binding: &CoreApprovalBinding,
        granted: bool,
        approver: &str,
        cancellation: &CancellationToken,
    ) -> Result<CoreOutcome, EvolutionCoreError> {
        let record = self.repository.get(request_id).await?;
        if record.request.tier != EvolutionTier::Core {
            return Err(EvolutionCoreError::NotCoreRequest);
        }
        let approval_id = ApprovalId::new(approval_id(request_id));
        // The decision on record outlives the approval row: startup prunes approvals whose
        // Task moved on, so a resume never depends on the row once the decision is durable.
        let recorded = self.recorded_decision(request_id).await?;
        let approval = match self.approvals.get(&approval_id).await {
            Ok(approval) => Some(approval),
            // Startup prunes the row once the Task stopped waiting. From then on the
            // decision on record, or the halt marker a Task-first halt left on the Task,
            // is what identifies the request; whether either exists is checked below.
            Err(ApprovalError::NotFound { .. }) => None,
            Err(error) => return Err(error.into()),
        };
        if let Some(approval) = &approval
            && (approval.task_id != binding.task_id || approval.attempt_id != binding.attempt_id)
        {
            return Err(EvolutionCoreError::BindingMismatch);
        }
        let approved_commit = approval
            .as_ref()
            .map(|approval| approval.worktree_head.clone())
            .or_else(|| {
                recorded
                    .as_ref()
                    .filter(|decision| decision.granted)
                    .map(|decision| decision.commit.clone())
            });
        if let Some(decision) = &recorded
            && decision.granted != granted
        {
            // The opposite decision is already on record; this call disagrees with it.
            return Err(status_conflict(request_id, record.status));
        }
        // A refusal is durable before the Task moves: a crash between its record and the
        // gate leaves `Rejected` with the Task still waiting, so the gate is called again.
        // The durable binding is checked before either recovery branch: once the approval
        // row is gone, the decision itself is the only record of the Task and Attempt it
        // was given for. A foreign binding is refused without a write, exactly as with a
        // live approval; the halts below are for the exact binding only.
        if approval.is_none()
            && let Some(decision) = &recorded
            && (decision.task_id.as_deref() != Some(binding.task_id.as_str())
                || decision.attempt_id.as_deref() != Some(binding.attempt_id.as_str()))
        {
            return Err(EvolutionCoreError::BindingMismatch);
        }
        if record.status == EvolutionStatus::NeedsHumanCheck
            || (approval.is_none() && recorded.is_none())
        {
            // A Task-first halt committed its Task transition and lost the evolution
            // write (with or without a restart in between): finish it from the marker,
            // exactly once, before any missing-approval error is reported.
            if let Some(outcome) = self
                .recover_committed_halt(request_id, binding, &approval_id, &record)
                .await?
            {
                return Ok(outcome);
            }
        }
        if record.status == EvolutionStatus::Rejected
            && recorded.as_ref().is_some_and(|decision| !decision.granted)
            && !granted
        {
            let task = self.tasks.get(&binding.task_id).await?;
            if task.status == TaskStatus::WaitingApproval && approval.is_some() {
                self.gate
                    .decide(
                        &binding.task_id,
                        &approval_id,
                        granted,
                        self.now_millis(),
                        cancellation.clone(),
                    )
                    .await?;
            }
            if approval.is_none()
                && matches!(
                    task.status,
                    TaskStatus::WaitingApproval | TaskStatus::NeedsHumanCheck
                )
            {
                // Nothing is left for the gate to deny: the Task must not wait forever on
                // a decision that was already taken. A Task already `NeedsHumanCheck` is
                // only this halt when its newest event says so; the helper verifies that.
                return self
                    .halt_waiting_task(
                        request_id,
                        &record.request.target,
                        EvolutionStatus::Rejected,
                        binding,
                        &approval_id,
                        "rejection recorded; approval row pruned",
                    )
                    .await;
            }
            return Ok(CoreOutcome::Rejected {
                reason: "rejected by human".to_string(),
            });
        }

        match record.status {
            EvolutionStatus::Applied => {
                let Some(commit) = approved_commit.clone() else {
                    return Err(EvolutionCoreError::MissingApproval);
                };
                let task = self.tasks.get(&binding.task_id).await?;
                if let Some(approval) = approval.filter(|approval| approval.status == "approved") {
                    // The ticket step belongs to the resumed Turn: the Task must be `Running`
                    // again, as it was for `Applied` itself.
                    if task.status != TaskStatus::Running {
                        return Err(EvolutionCoreError::TaskNotRunning {
                            status: task.status,
                        });
                    }
                    return self
                        .finish_apply(
                            request_id,
                            binding,
                            &approval_id,
                            &approval.snapshot_hash,
                            commit,
                        )
                        .await;
                }
                // No approval left to consume: if the Task still waits on this decision
                // (`Running` without the completion), finish the transition, also on a
                // retry of a completion that did not commit; nothing executes after
                // approval, so there is no ticket step left. An Operation that exists but
                // did not succeed (`Executing`/`Unknown`) is left to recovery and a human.
                let completable = self
                    .operations
                    .find_by_idempotency_key(&format!("evolution-{}", request_id.as_str()))
                    .await?
                    .map(|operation| operation.status == "Succeeded")
                    .unwrap_or(true);
                if task.status == TaskStatus::Running && completable {
                    self.stop_task(
                        binding,
                        &approval_id,
                        TaskStatus::Completed,
                        "evolution_applied",
                        format!(
                            r#"{{"request_id":"{}","commit":"{commit}"}}"#,
                            request_id.as_str()
                        ),
                        "-completion",
                    )
                    .await?;
                } else if task.status == TaskStatus::Completed && completable {
                    // Retryable lock release: the completion committed but the status read
                    // after it failed, so the leases were kept. The fence inside the
                    // storage transaction keeps this idempotent on every later retry.
                    self.release_if_still(binding, &[TaskStatus::Completed])
                        .await;
                }
                return Ok(CoreOutcome::Applied { commit });
            }
            EvolutionStatus::AwaitingApproval => {
                let Some(approval) = approval.as_ref() else {
                    return Err(EvolutionCoreError::MissingApproval);
                };
                let task = self.tasks.get(&binding.task_id).await?;
                // `requested`: the decision itself. Already decided with the Task still
                // `WaitingApproval`: the gate committed the decision but the Task transition
                // did not, so the gate is called again and applies it.
                let deciding =
                    approval.status == "requested" || task.status == TaskStatus::WaitingApproval;
                if deciding && recorded.is_none() {
                    // The first decision: everything Core can check is checked, then the
                    // decision is durable BEFORE the gate makes the Task eligible to
                    // resume. A crash between the two leaves a decision row that the
                    // retry above completes, with exactly one `HumanDecided`.
                    if granted && approver.trim().is_empty() {
                        return Err(StorageError::PreconditionFailed {
                            reason: "a grant requires the approver's identity".to_string(),
                        }
                        .into());
                    }
                    if let Some(halt) = self
                        .check_decidable(request_id, binding, &record, approval, &approval_id)
                        .await?
                    {
                        return Ok(halt);
                    }
                    // Checked right before the first durable write: a decision recorded
                    // here is final even when the gate below reports cancellation, and a
                    // retry with the opposite answer is refused. Cancellation after this
                    // write does not undo the decision.
                    if cancellation.is_cancelled() {
                        return Err(ApprovalError::Lock(
                            crate::contracts::errors::LockError::Cancelled {
                                task_id: binding.task_id.to_string(),
                            },
                        )
                        .into());
                    }
                    self.record(
                        request_id,
                        &record.request.target,
                        EvolutionStatus::AwaitingApproval,
                        if granted {
                            EvolutionStatus::Validating
                        } else {
                            EvolutionStatus::Rejected
                        },
                        decided_event(
                            granted,
                            approver,
                            approved_commit.clone(),
                            Some(approval.snapshot_hash.clone()),
                            binding,
                        ),
                    )
                    .await?;
                }
                if deciding {
                    self.gate
                        .decide(
                            &binding.task_id,
                            &approval_id,
                            granted,
                            self.now_millis(),
                            cancellation.clone(),
                        )
                        .await?;
                }
                match self.approvals.get(&approval_id).await?.status.as_str() {
                    "denied" if !granted => {}
                    "approved" if granted => {}
                    _ => return Err(status_conflict(request_id, record.status)),
                }
                return Ok(if granted {
                    // The gate queued the Task (`WaitingApproval -> Queued`); only the
                    // scheduler may move it onto `Running`. The resumed Turn calls back.
                    CoreOutcome::ResumePending {
                        reason: "approved; waiting for the scheduler to resume the task"
                            .to_string(),
                    }
                } else {
                    CoreOutcome::Rejected {
                        reason: "rejected by human".to_string(),
                    }
                });
            }
            EvolutionStatus::Validating if granted && approved_commit.is_some() => {}
            _ => return Err(status_conflict(request_id, record.status)),
        }

        // The resumed Turn: the scheduler moved the Task `Queued -> Running` and holds the
        // locks. Nothing below starts the Task.
        let task = self.tasks.get(&binding.task_id).await?;
        if task.status == TaskStatus::WaitingApproval && approval.is_some() {
            // The gate committed the decision but the Task transition did not: call it
            // again, it applies the transition for a persisting decision. The decision row
            // is written first, so the resumed Turn never depends on the approval row.
            // The `Validating -> Validating` self-transition carries only that row: it is
            // the resume point the pruned-approval path reads.
            if recorded.is_none() {
                self.record(
                    request_id,
                    &record.request.target,
                    record.status,
                    record.status,
                    decided_event(
                        granted,
                        approver,
                        approved_commit.clone(),
                        approval
                            .as_ref()
                            .map(|approval| approval.snapshot_hash.clone()),
                        binding,
                    ),
                )
                .await?;
            }
            self.gate
                .decide(
                    &binding.task_id,
                    &approval_id,
                    granted,
                    self.now_millis(),
                    cancellation.clone(),
                )
                .await?;
            return Ok(CoreOutcome::ResumePending {
                reason: "approved; waiting for the scheduler to resume the task".to_string(),
            });
        }
        if task.status == TaskStatus::NeedsHumanCheck {
            // A running-path halt moved the Task off `Running` and lost its evolution
            // write: the marker on the Task finishes it, without a second transition.
            if let Some(outcome) = self
                .recover_committed_halt(request_id, binding, &approval_id, &record)
                .await?
            {
                return Ok(outcome);
            }
        }
        if task.status != TaskStatus::Running {
            return Err(EvolutionCoreError::TaskNotRunning {
                status: task.status,
            });
        }
        let now = self.now_millis();
        let held = self
            .locks
            .held_keys(&binding.task_id, &binding.attempt_id, now)
            .await?;
        if let Some(key) = self.resource_keys.iter().find(|key| !held.contains(key)) {
            return Err(EvolutionCoreError::LockNotHeld { key: key.clone() });
        }
        if recorded.is_none() {
            // From `Validating` without a decision row (a crash between the gate and the
            // ledger of an older record): the decision is recorded now, exactly once.
            self.record(
                request_id,
                &record.request.target,
                record.status,
                record.status,
                decided_event(granted, approver, approved_commit.clone(), None, binding),
            )
            .await?;
        }
        if cancellation.is_cancelled() {
            return Ok(CoreOutcome::ResumePending {
                reason: "cancelled".to_string(),
            });
        }

        let commit = approved_commit.ok_or(EvolutionCoreError::MissingApproval)?;
        let worktree = match self.worktree.resolve(request_id.as_str()) {
            Ok(path) => path,
            Err(CoreWorktreeError::Missing) => {
                return self
                    .halt_task(
                        request_id,
                        &record.request.target,
                        binding,
                        &approval_id,
                        "worktree not found",
                    )
                    .await;
            }
            Err(error) => return Err(error.into()),
        };
        let workdir = worktree.to_string_lossy().to_string();
        let snapshot = match self.state.snapshot(workdir.clone()).await {
            Ok(snapshot) => snapshot,
            Err(_) => {
                return self
                    .halt_task(
                        request_id,
                        &record.request.target,
                        binding,
                        &approval_id,
                        "worktree state unreadable",
                    )
                    .await;
            }
        };
        let validation = SnapshotValidator::new(self.state.clone())
            .validate(&snapshot, workdir)
            .await?;
        let parent = self.worktree.first_parent(&worktree, &commit)?;
        let approved_snapshot = match approval.as_ref() {
            Some(approval) => approval.snapshot_hash.clone(),
            None => {
                // The decision row carries the approved hash. Rows written before it was
                // persisted fall back to the clean-Worktree contract: the approval was
                // created right after `commit_all`, so a clean Worktree at the approved
                // commit holds exactly the content that was approved.
                match recorded
                    .as_ref()
                    .and_then(|decision| decision.snapshot_hash.clone())
                {
                    Some(hash) => hash,
                    None => {
                        if self.worktree.has_uncommitted_changes(&worktree)? {
                            return self
                                .halt_task(
                                    request_id,
                                    &record.request.target,
                                    binding,
                                    &approval_id,
                                    "worktree drifted since approval",
                                )
                                .await;
                        }
                        snapshot.state_hash.clone()
                    }
                }
            }
        };
        if snapshot.head != commit
            || snapshot.state_hash != approved_snapshot
            || validation != WorktreeValidation::Match
        {
            return self
                .halt_task(
                    request_id,
                    &record.request.target,
                    binding,
                    &approval_id,
                    "worktree drifted since approval",
                )
                .await;
        }
        if parent.as_deref() != record.request.stable_commit.as_deref() {
            return self
                .halt_task(
                    request_id,
                    &record.request.target,
                    binding,
                    &approval_id,
                    "approved commit is not on the stable commit",
                )
                .await;
        }
        // The binding's Session must be the Attempt's persisted Session before `Applied`
        // depends on it; the ticket step repeats the check as a second control.
        if self
            .tasks
            .attempt_session(&binding.task_id, &binding.attempt_id)
            .await?
            != Some(binding.session_id.clone())
        {
            return Err(EvolutionCoreError::SessionMismatch);
        }
        // Locks may have expired while the Worktree was validated.
        let held = self
            .locks
            .held_keys(&binding.task_id, &binding.attempt_id, self.now_millis())
            .await?;
        if let Some(key) = self.resource_keys.iter().find(|key| !held.contains(key)) {
            return Err(EvolutionCoreError::LockNotHeld { key: key.clone() });
        }

        // `Applied` first: it is the record of "approved and gated". The ticket step below
        // never executes anything, so a crash between the two leaves nothing half-done. A
        // resume whose approval row is gone skips the ticket step: nothing executes after
        // approval, so nothing is left to authorize.
        self.record(
            request_id,
            &record.request.target,
            EvolutionStatus::Validating,
            EvolutionStatus::Applied,
            EvolutionAuditEvent::Applied {
                digest_or_commit: commit.clone(),
            },
        )
        .await?;
        let Some(snapshot_hash) = approval
            .as_ref()
            .map(|approval| approval.snapshot_hash.clone())
        else {
            self.complete_without_ticket(request_id, binding, &commit)
                .await?;
            return Ok(CoreOutcome::Applied { commit });
        };
        self.finish_apply(request_id, binding, &approval_id, &snapshot_hash, commit)
            .await
    }

    /// Escalates a Skill/Tool request to Core on a new human authorization and runs the Core pipeline.
    ///
    /// Enforcement points: an empty patch is refused with `PreconditionFailed` before any
    /// ledger write; the audited ledger `change_tier` requires a new `authorization_ref`, a
    /// 40-hex `stable_commit` and a non-terminal request, and enforces the status the caller
    /// read inside its own transaction; tier, status `Requested` and the
    /// `ValidationStarted { gate: "core_escalation" }` restart marker commit together, so the
    /// approval the request ends up with is bound to a gated commit. De-escalation is not
    /// exposed here.
    pub async fn escalate_to_core(
        &self,
        request_id: &RequestId,
        stable_commit: String,
        authorization_ref: String,
        patch: &[u8],
        binding: &CoreApprovalBinding,
        cancellation: &CancellationToken,
    ) -> Result<CoreOutcome, EvolutionCoreError> {
        if patch.is_empty() {
            return Err(StorageError::PreconditionFailed {
                reason: "escalation to Core requires a patch".to_string(),
            }
            .into());
        }
        let record = self.repository.get(request_id).await?;
        if record.request.tier == EvolutionTier::Core {
            return Err(EvolutionCoreError::TierChangeRefused {
                current: EvolutionTier::Core,
            });
        }
        // Only an untouched or still-unapproved request may change tier: a request whose
        // pipeline is running (`Validating`) or that already ended has no forward path here.
        if !matches!(
            record.status,
            EvolutionStatus::Requested | EvolutionStatus::AwaitingApproval
        ) {
            return Err(StorageError::PreconditionFailed {
                reason: format!(
                    "a request in status {} cannot be escalated",
                    record.status.as_str()
                ),
            }
            .into());
        }
        self.repository
            .change_tier(
                request_id,
                EvolutionTier::Core,
                EvolutionTarget::CorePatch { paths: Vec::new() },
                Some(stable_commit),
                authorization_ref,
                record.status,
                true,
                (self.clock)(),
            )
            .await?;
        self.run(request_id, patch, binding, cancellation).await
    }

    /// Removes the Worktree and branch of a final request once the retention window elapsed.
    ///
    /// Enforcement point: a Worktree with uncommitted content is kept and the request
    /// becomes `NeedsHumanCheck`; nothing is ever force-removed. A branch whose Worktree is
    /// already gone (an earlier removal stopped between the two) is deleted, so the cleanup
    /// is retryable. A request that ended in `NeedsHumanCheck` keeps its Worktree and
    /// branch whatever the retention window: the Worktree is the evidence a human has to
    /// inspect, and a clean tree says nothing about gate processes that may still run.
    /// Ignored files other than the gate build output are kept as well, because a
    /// non-forced `git worktree remove` would delete them.
    pub async fn cleanup(
        &self,
        request_id: &RequestId,
    ) -> Result<CleanupOutcome, EvolutionCoreError> {
        let record = self.repository.get(request_id).await?;
        if !is_final(record.status) {
            return Err(status_conflict(request_id, record.status));
        }
        if record.status == EvolutionStatus::NeedsHumanCheck {
            return Ok(CleanupOutcome::Retained {
                reason: "needs human inspection; remove the worktree manually".to_string(),
            });
        }
        let now = (self.clock)();
        if now
            < record.updated_at_millis.saturating_add(
                i64::try_from(self.policy.worktree_retention_millis).unwrap_or(i64::MAX),
            )
        {
            return Ok(CleanupOutcome::Retained {
                reason: "retention window not elapsed".to_string(),
            });
        }
        let worktree = match self.worktree.resolve(request_id.as_str()) {
            Ok(path) => path,
            Err(CoreWorktreeError::Missing) => {
                return Ok(if self.worktree.remove_branch(request_id.as_str())? {
                    CleanupOutcome::Removed
                } else {
                    CleanupOutcome::Absent
                });
            }
            Err(error) => return Err(error.into()),
        };
        if self.worktree.has_uncommitted_changes(&worktree)? {
            let reason = CoreWorktreeError::NotClean.audit_reason().to_string();
            self.record(
                request_id,
                &record.request.target,
                record.status,
                EvolutionStatus::NeedsHumanCheck,
                EvolutionAuditEvent::NeedsHumanCheck {
                    reason: reason.clone(),
                },
            )
            .await?;
            return Ok(CleanupOutcome::Retained { reason });
        }
        if self.worktree.has_ignored_files(&worktree)? {
            return Ok(CleanupOutcome::Retained {
                reason: "ignored files present; remove the worktree manually".to_string(),
            });
        }
        self.worktree.remove(&worktree, request_id.as_str())?;
        Ok(CleanupOutcome::Removed)
    }

    /// Consumes the one-shot ticket for an `Applied` request and completes the bound Task.
    ///
    /// The existing ticket API is fused with an Operation row (`begin_execution` issues and
    /// consumes the ticket in one transaction); nothing executes afterwards, so the Operation
    /// is completed `Succeeded` immediately. A failure between the two leaves `Executing`,
    /// which recovery turns into `Unknown` and a human closes. The Task ends on the legal
    /// `Running -> Completed` edge and its locks are released.
    async fn finish_apply(
        &self,
        request_id: &RequestId,
        binding: &CoreApprovalBinding,
        approval_id: &ApprovalId,
        snapshot_hash: &str,
        commit: String,
    ) -> Result<CoreOutcome, EvolutionCoreError> {
        let now = self.now_millis();
        let operation_id = OperationId::new(format!("evolution-{}", request_id.as_str()));
        let event_payload = format!(
            r#"{{"request_id":"{}","commit":"{}"}}"#,
            request_id.as_str(),
            commit
        );
        let ticket_step = async {
            self.operations
                .begin_execution(OperationExecutionRequest {
                    operation: OperationRecord {
                        operation_id: operation_id.clone(),
                        task_id: binding.task_id.clone(),
                        attempt_id: binding.attempt_id.clone(),
                        tool_name: CORE_OPERATION_TOOL.to_string(),
                        args_hash: digest(&commit),
                        status: "Pending".to_string(),
                        result_json: None,
                        created_at_millis: now,
                        claimed_at_millis: None,
                        completed_at_millis: None,
                    },
                    // Bound in the same transaction as the ticket: a second begin for the
                    // same request conflicts here, never on the ticket id alone.
                    idempotency_key: Some(format!("evolution-{}", request_id.as_str())),
                    ticket_id: format!("evolution-{}", request_id.as_str()),
                    approval_id: approval_id.clone(),
                    session_id: binding.session_id.clone(),
                    workdir: self
                        .worktree
                        .resolve(request_id.as_str())
                        .map(|path| path.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    snapshot_hash: snapshot_hash.to_string(),
                    allow_network: false,
                    event_kind: "OperationExecuting".to_string(),
                    event_payload: event_payload.clone(),
                    outbox_event_id: None,
                    outbox_topic: None,
                    timestamp_millis: now,
                })
                .await?;
            self.operations
                .complete_execution(OperationCompletion {
                    operation_id,
                    outcome: OperationOutcome::Succeeded,
                    result_json: Some(event_payload.clone()),
                    event_kind: "OperationSucceeded".to_string(),
                    event_payload: format!(r#"{{"request_id":"{}"}}"#, request_id.as_str()),
                    outbox_event_id: None,
                    outbox_topic: None,
                    timestamp_millis: self.now_millis(),
                })
                .await
        }
        .await;
        if let Err(error) = ticket_step {
            // `Applied` is already recorded and stays so; the request is complete, only the
            // ticket step is missing. The Task must not stay `Running` with its locks: it
            // moves to `NeedsHumanCheck` and a human confirms the applied commit.
            tracing::error!(
                request_id = %request_id.as_str(),
                error = %error,
                "evolution applied but its ticket step failed"
            );
            self.stop_task(
                binding,
                approval_id,
                TaskStatus::NeedsHumanCheck,
                "evolution_applied_ticket_failed",
                format!(
                    r#"{{"request_id":"{}","commit":"{commit}"}}"#,
                    request_id.as_str()
                ),
                "",
            )
            .await?;
            return Err(error.into());
        }
        self.stop_task(
            binding,
            approval_id,
            TaskStatus::Completed,
            "evolution_applied",
            event_payload,
            "",
        )
        .await?;
        Ok(CoreOutcome::Applied { commit })
    }

    /// Moves the bound Task off `Running` on the legal edge to `to` and releases its locks.
    ///
    /// `event_suffix` keeps the outbox event id distinct when a completion is retried after
    /// the first attempt did not commit the Task row (`"-completion"`); the usual id has no
    /// suffix.
    async fn stop_task(
        &self,
        binding: &CoreApprovalBinding,
        approval_id: &ApprovalId,
        to: TaskStatus,
        event_kind: &str,
        event_payload: String,
        event_suffix: &str,
    ) -> Result<(), EvolutionCoreError> {
        self.tasks
            .commit_transition(TaskTransition {
                task_id: binding.task_id.clone(),
                from: TaskStatus::Running,
                to,
                event_kind: event_kind.to_string(),
                event_payload,
                outbox_event_id: format!(
                    "evolution-{event_kind}-{}{event_suffix}",
                    approval_id.as_str()
                ),
                outbox_topic: "task.approval".to_string(),
                timestamp_millis: self.now_millis(),
            })
            .await?;
        self.tokens
            .lock()
            .expect("token manager lock")
            .apply_task_status(&binding.task_id, to);
        self.release_if_still(binding, &[to]).await;
        Ok(())
    }

    /// Records `Validating -> NeedsHumanCheck` and moves the bound Task off `Running`.
    ///
    /// Task-first and retryable, like `halt_waiting_task`: the Task transition carries
    /// the halt marker (request, approval and attempt); when the evolution write after it
    /// fails, `decide` finishes the halt from that marker on the retry without repeating
    /// the transition.
    async fn halt_task(
        &self,
        request_id: &RequestId,
        target: &EvolutionTarget,
        binding: &CoreApprovalBinding,
        approval_id: &ApprovalId,
        reason: &str,
    ) -> Result<CoreOutcome, EvolutionCoreError> {
        if self
            .halt_committed(&binding.task_id, request_id, approval_id, binding)
            .await?
            .is_none()
        {
            self.stop_task(
                binding,
                approval_id,
                TaskStatus::NeedsHumanCheck,
                HALT_EVENT_KIND,
                halt_payload(request_id, approval_id, binding, reason),
                "",
            )
            .await?;
        }
        self.needs_human_check(request_id, target, reason).await?;
        Ok(CoreOutcome::NeedsHumanCheck {
            reason: reason.to_string(),
        })
    }

    /// Finishes a Task-first halt whose Task transition committed but whose evolution
    /// write did not: the marker on the Task (not the approval row, which startup may
    /// have pruned) names the request, the derived approval id and the attempt, so the
    /// binding is verified before anything is written. `Ok(None)` when the Task carries
    /// no such halt; an unrelated halt is never mistaken for this one.
    async fn recover_committed_halt(
        &self,
        request_id: &RequestId,
        binding: &CoreApprovalBinding,
        approval_id: &ApprovalId,
        record: &EvolutionRecord,
    ) -> Result<Option<CoreOutcome>, EvolutionCoreError> {
        let Some(reason) = self
            .halt_committed(&binding.task_id, request_id, approval_id, binding)
            .await?
        else {
            return Ok(None);
        };
        if record.status != EvolutionStatus::NeedsHumanCheck {
            self.record(
                request_id,
                &record.request.target,
                record.status,
                EvolutionStatus::NeedsHumanCheck,
                EvolutionAuditEvent::NeedsHumanCheck {
                    reason: reason.clone(),
                },
            )
            .await?;
        }
        self.release_if_still(binding, &[TaskStatus::NeedsHumanCheck])
            .await;
        Ok(Some(CoreOutcome::NeedsHumanCheck { reason }))
    }

    /// Records `from -> NeedsHumanCheck` and takes a Task that still waits on the
    /// approval (`WaitingApproval -> NeedsHumanCheck`, a legal edge) off it, so nothing
    /// waits on a decision that can no longer be applied or denied.
    /// The Task moves first, like `halt_task`: a request already marked
    /// `NeedsHumanCheck` with a Task left `WaitingApproval` has no retry path.
    async fn halt_waiting_task(
        &self,
        request_id: &RequestId,
        target: &EvolutionTarget,
        from: EvolutionStatus,
        binding: &CoreApprovalBinding,
        approval_id: &ApprovalId,
        reason: &str,
    ) -> Result<CoreOutcome, EvolutionCoreError> {
        // Retryable: the Task transition commits first. When the evolution write after it
        // fails, the retry finds the Task already `NeedsHumanCheck`; only the newest
        // event of the Task naming this request and approval proves that this halt
        // committed, never a Task halted for another reason (that one fails the transition).
        if self
            .halt_committed(&binding.task_id, request_id, approval_id, binding)
            .await?
            .is_none()
        {
            self.tasks
                .commit_transition(TaskTransition {
                    task_id: binding.task_id.clone(),
                    from: TaskStatus::WaitingApproval,
                    to: TaskStatus::NeedsHumanCheck,
                    event_kind: HALT_EVENT_KIND.to_string(),
                    event_payload: halt_payload(request_id, approval_id, binding, reason),
                    outbox_event_id: format!(
                        "evolution-waiting-needs-human-check-{}",
                        approval_id.as_str()
                    ),
                    outbox_topic: "task.approval".to_string(),
                    timestamp_millis: self.now_millis(),
                })
                .await?;
        }
        self.record(
            request_id,
            target,
            from,
            EvolutionStatus::NeedsHumanCheck,
            EvolutionAuditEvent::NeedsHumanCheck {
                reason: reason.to_string(),
            },
        )
        .await?;
        self.tokens
            .lock()
            .expect("token manager lock")
            .apply_task_status(&binding.task_id, TaskStatus::NeedsHumanCheck);
        self.release_if_still(binding, &[TaskStatus::NeedsHumanCheck])
            .await;
        Ok(CoreOutcome::NeedsHumanCheck {
            reason: reason.to_string(),
        })
    }

    /// The halt marker of this request on the Task: `Some(reason)` when the Task is
    /// `NeedsHumanCheck` and its newest event is a Task-first halt naming this request,
    /// the derived approval id and this Attempt. The marker is what a retry and the
    /// pruned-approval recovery recognize; an unrelated halt never matches.
    async fn halt_committed(
        &self,
        task_id: &TaskId,
        request_id: &RequestId,
        approval_id: &ApprovalId,
        binding: &CoreApprovalBinding,
    ) -> Result<Option<String>, EvolutionCoreError> {
        if self.tasks.get(task_id).await?.status != TaskStatus::NeedsHumanCheck {
            return Ok(None);
        }
        let Some(event) = self.tasks.latest_event(task_id).await? else {
            return Ok(None);
        };
        if event.kind != HALT_EVENT_KIND {
            return Ok(None);
        }
        // The payload is written by `halt_payload` in exactly this shape; string matching
        // keeps the comparison free of a JSON parser in the runtime layer.
        let prefix = format!(
            r#"{{"request_id":"{}","approval_id":"{}","attempt_id":"{}","#,
            request_id.as_str(),
            approval_id.as_str(),
            binding.attempt_id.as_str()
        );
        if !event.payload.starts_with(&prefix) {
            return Ok(None);
        }
        // The payload is written by the halt itself from a fixed reason text, so a
        // plain split on the first closing quote is exact; halt reasons must never
        // contain a double quote.
        let reason = event
            .payload
            .split_once(r#""reason":""#)
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(reason, _)| reason.to_string());
        Ok(reason)
    }

    /// Releases the Task's Attempt locks only while it still has one of `statuses`.
    ///
    /// The release is keyed by Task and Attempt, so the status fence and the delete share
    /// one storage transaction: a requeue that committed before it keeps its new leases,
    /// and one that commits after it acquires afresh. No Task read happens here.
    async fn release_if_still(&self, binding: &CoreApprovalBinding, statuses: &[TaskStatus]) {
        if let Err(error) = self
            .locks
            .release_all_if_status(&binding.task_id, &binding.attempt_id, statuses)
            .await
        {
            tracing::error!(
                task_id = %binding.task_id,
                error = %error,
                "fenced resource lock release after an evolution decision failed; locks kept"
            );
        }
    }

    async fn started(
        &self,
        request_id: &RequestId,
        target: &EvolutionTarget,
        gate: &str,
    ) -> Result<(), EvolutionCoreError> {
        self.record(
            request_id,
            target,
            EvolutionStatus::Validating,
            EvolutionStatus::Validating,
            EvolutionAuditEvent::ValidationStarted {
                gate: Some(gate.to_string()),
            },
        )
        .await
    }

    async fn finished(
        &self,
        request_id: &RequestId,
        target: &EvolutionTarget,
        gate: &str,
        passed: bool,
        detail: Option<&str>,
    ) -> Result<(), EvolutionCoreError> {
        self.record(
            request_id,
            target,
            EvolutionStatus::Validating,
            EvolutionStatus::Validating,
            EvolutionAuditEvent::ValidationFinished {
                gate: Some(gate.to_string()),
                passed,
                detail: detail.map(str::to_string),
            },
        )
        .await
    }

    async fn reject(
        &self,
        request_id: &RequestId,
        target: &EvolutionTarget,
        gate: &str,
        reason: &str,
    ) -> Result<CoreOutcome, EvolutionCoreError> {
        self.record(
            request_id,
            target,
            EvolutionStatus::Validating,
            EvolutionStatus::Rejected,
            EvolutionAuditEvent::ValidationFinished {
                gate: Some(gate.to_string()),
                passed: false,
                detail: Some(reason.to_string()),
            },
        )
        .await?;
        Ok(CoreOutcome::Rejected {
            reason: reason.to_string(),
        })
    }

    async fn fail(
        &self,
        request_id: &RequestId,
        target: &EvolutionTarget,
        reason: &str,
    ) -> Result<CoreOutcome, EvolutionCoreError> {
        self.record(
            request_id,
            target,
            EvolutionStatus::Validating,
            EvolutionStatus::Failed,
            EvolutionAuditEvent::Failed {
                reason: reason.to_string(),
            },
        )
        .await?;
        Ok(CoreOutcome::Failed {
            reason: reason.to_string(),
        })
    }

    async fn needs_human_check(
        &self,
        request_id: &RequestId,
        target: &EvolutionTarget,
        reason: &str,
    ) -> Result<CoreOutcome, EvolutionCoreError> {
        self.record(
            request_id,
            target,
            EvolutionStatus::Validating,
            EvolutionStatus::NeedsHumanCheck,
            EvolutionAuditEvent::NeedsHumanCheck {
                reason: reason.to_string(),
            },
        )
        .await?;
        Ok(CoreOutcome::NeedsHumanCheck {
            reason: reason.to_string(),
        })
    }

    async fn cancel(
        &self,
        request_id: &RequestId,
        target: &EvolutionTarget,
        from: EvolutionStatus,
    ) -> Result<CoreOutcome, EvolutionCoreError> {
        self.record(
            request_id,
            target,
            from,
            EvolutionStatus::Failed,
            EvolutionAuditEvent::Failed {
                reason: "cancelled".to_string(),
            },
        )
        .await?;
        Ok(CoreOutcome::Cancelled)
    }

    /// Records `Validating -> Rejected` with the reason and restores the Worktree. A restore
    /// that fails keeps the Worktree and is reported in the outcome, not in the audit row.
    /// The restore runs even when the status write fails: a ledger error must not leave the
    /// applied patch behind for the next attempt.
    async fn refuse_and_discard(
        &self,
        request_id: &RequestId,
        target: &EvolutionTarget,
        gate: &str,
        reason: impl Into<String>,
        worktree: &Path,
    ) -> Result<CoreOutcome, EvolutionCoreError> {
        let reason = reason.into();
        let written = self.reject(request_id, target, gate, &reason).await;
        let (written, restored) = self.restore_then(worktree, written).await;
        let mut outcome = written?;
        if !restored {
            outcome = discarded_failed(outcome);
        }
        Ok(outcome)
    }

    /// Records `Validating -> Failed { cancelled }` and restores the Worktree.
    async fn cancel_and_discard(
        &self,
        request_id: &RequestId,
        target: &EvolutionTarget,
        worktree: &Path,
    ) -> Result<CoreOutcome, EvolutionCoreError> {
        let written = self
            .cancel(request_id, target, EvolutionStatus::Validating)
            .await;
        let (written, restored) = self.restore_then(worktree, written).await;
        let mut outcome = written?;
        if !restored {
            outcome = discarded_failed(outcome);
        }
        Ok(outcome)
    }

    /// Restores the Worktree independently of the status write's result, then hands the
    /// write's result back together with whether the restore succeeded.
    async fn restore_then(
        &self,
        worktree: &Path,
        written: Result<CoreOutcome, EvolutionCoreError>,
    ) -> (Result<CoreOutcome, EvolutionCoreError>, bool) {
        let restored = match self.worktree.discard_changes(worktree) {
            Ok(()) => true,
            Err(error) => {
                tracing::error!(
                    error = %error,
                    "the applied patch could not be discarded after a refused gate"
                );
                false
            }
        };
        (written, restored)
    }

    /// The approval `gate.request` would create, when it already exists and matches this
    /// binding and the snapshot; `false` means a new one must be requested.
    async fn existing_approval(
        &self,
        approval_id: &ApprovalId,
        binding: &CoreApprovalBinding,
        snapshot: &WorktreeSnapshot,
    ) -> Result<bool, EvolutionCoreError> {
        match self.approvals.get(approval_id).await {
            Ok(approval) => {
                if approval.task_id != binding.task_id
                    || approval.attempt_id != binding.attempt_id
                    || approval.snapshot_hash != snapshot.state_hash
                {
                    return Err(EvolutionCoreError::BindingMismatch);
                }
                Ok(true)
            }
            Err(ApprovalError::NotFound { .. }) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// The durable human decision, with the commit it approved and the Task and Attempt it
    /// was given for (older rows without them read as `None`, which never matches a binding).
    async fn recorded_decision(
        &self,
        request_id: &RequestId,
    ) -> Result<Option<RecordedDecision>, EvolutionCoreError> {
        Ok(self
            .repository
            .list_audit(request_id)
            .await?
            .into_iter()
            .rev()
            .find_map(|event| match event {
                EvolutionAuditEvent::HumanDecided {
                    granted,
                    approver: _,
                    commit,
                    task_id,
                    attempt_id,
                    snapshot_hash,
                } => Some(RecordedDecision {
                    granted,
                    commit: commit.unwrap_or_default(),
                    task_id,
                    attempt_id,
                    snapshot_hash,
                }),
                _ => None,
            }))
    }

    /// Checks what Core can verify before a human decision is made durable: the approval is
    /// still `requested` for this binding, the approved commit is what the Worktree has,
    /// its first parent is the stable commit.
    ///
    /// Enforcement point (approval invariant): Worktree drift is never a bare error that
    /// leaves the request waiting; it records `<from> -> NeedsHumanCheck` and takes the
    /// waiting Task to `NeedsHumanCheck`. `Ok(Some(outcome))` is that halt; `Ok(None)`
    /// means the decision may be recorded.
    async fn check_decidable(
        &self,
        request_id: &RequestId,
        binding: &CoreApprovalBinding,
        record: &EvolutionRecord,
        approval: &ApprovalRecord,
        approval_id: &ApprovalId,
    ) -> Result<Option<CoreOutcome>, EvolutionCoreError> {
        if approval.task_id != binding.task_id || approval.attempt_id != binding.attempt_id {
            return Err(EvolutionCoreError::BindingMismatch);
        }
        // A Worktree that is confirmed gone can never match the approved snapshot: the
        // same halt as HEAD drift. Other Git failures stay errors, so a transient read
        // failure does not become a permanent halt.
        let worktree = match self.worktree.resolve(request_id.as_str()) {
            Ok(path) => path,
            Err(CoreWorktreeError::Missing) => {
                return self
                    .halt_waiting_task(
                        request_id,
                        &record.request.target,
                        record.status,
                        binding,
                        approval_id,
                        "worktree missing before the decision",
                    )
                    .await
                    .map(Some);
            }
            Err(error) => return Err(error.into()),
        };
        let head = self.worktree.head(&worktree)?;
        let parent = self
            .worktree
            .first_parent(&worktree, &approval.worktree_head)?;
        if head != approval.worktree_head
            || parent.as_deref() != record.request.stable_commit.as_deref()
        {
            return self
                .halt_waiting_task(
                    request_id,
                    &record.request.target,
                    record.status,
                    binding,
                    approval_id,
                    "worktree drifted before the decision",
                )
                .await
                .map(Some);
        }
        Ok(None)
    }

    /// Ends the Task after `Applied` when no approval row is left to consume: nothing
    /// executes after approval, so the ticket step has nothing left to authorize.
    async fn complete_without_ticket(
        &self,
        request_id: &RequestId,
        binding: &CoreApprovalBinding,
        commit: &str,
    ) -> Result<(), EvolutionCoreError> {
        self.stop_task(
            binding,
            &ApprovalId::new(approval_id(request_id)),
            TaskStatus::Completed,
            "evolution_applied",
            format!(
                r#"{{"request_id":"{}","commit":"{commit}"}}"#,
                request_id.as_str()
            ),
            // A distinct event id: the first completion may have committed its event and
            // lost the Task row update, or never committed at all.
            "-completion",
        )
        .await
    }

    async fn record(
        &self,
        request_id: &RequestId,
        target: &EvolutionTarget,
        expected: EvolutionStatus,
        next: EvolutionStatus,
        event: EvolutionAuditEvent,
    ) -> Result<(), EvolutionCoreError> {
        self.repository
            .record_status(
                request_id,
                expected,
                EvolutionTier::Core,
                target,
                next,
                event,
                (self.clock)(),
            )
            .await?;
        // The counter is taken from the transition, never from a read after the write: a
        // ledger read that failed here would skip the Task cleanup the caller owes. Every
        // request this pipeline records is Core (see the `NotCoreRequest` guard in `run`).
        if is_final(next) {
            self.metrics.record_terminal(EvolutionTier::Core, next);
        }
        Ok(())
    }

    fn now_millis(&self) -> u64 {
        (self.clock)().max(0) as u64
    }
}

fn policy_violation(
    declared: &[String],
    touched: &[String],
    allowed_paths: &[String],
) -> Option<PolicyViolation> {
    for path in declared.iter().chain(touched) {
        let kind = match check_path_policy(path, allowed_paths) {
            PathPolicyVerdict::Allowed => continue,
            PathPolicyVerdict::Malformed => "malformed path",
            PathPolicyVerdict::Forbidden => "supervisor path",
            PathPolicyVerdict::NotAllowed => "path not allowed",
        };
        return Some(PolicyViolation {
            kind,
            path: path.clone(),
        });
    }
    if touched.is_empty() {
        Some(PolicyViolation {
            kind: "patch changed nothing",
            path: String::new(),
        })
    } else {
        None
    }
}

fn digest(value: &str) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn sanitize_approver(approver: &str) -> String {
    let approver = approver.trim();
    if approver.is_empty() {
        "unknown".to_string()
    } else {
        approver.chars().take(128).collect()
    }
}

/// The durable decision of one request.
struct RecordedDecision {
    granted: bool,
    commit: String,
    task_id: Option<String>,
    attempt_id: Option<String>,
    /// Snapshot hash the approval carried when the decision was recorded.
    snapshot_hash: Option<String>,
}

fn decided_event(
    granted: bool,
    approver: &str,
    commit: Option<String>,
    snapshot_hash: Option<String>,
    binding: &CoreApprovalBinding,
) -> EvolutionAuditEvent {
    EvolutionAuditEvent::HumanDecided {
        granted,
        approver: sanitize_approver(approver),
        commit,
        task_id: Some(binding.task_id.as_str().to_string()),
        attempt_id: Some(binding.attempt_id.as_str().to_string()),
        snapshot_hash,
    }
}

const HALT_EVENT_KIND: &str = "evolution_needs_human_check";

/// The Task event of a Task-first halt. `halt_committed` matches this exact shape, so the
/// request, the derived approval id and the Attempt identify the halt on a retry without
/// any approval row.
fn halt_payload(
    request_id: &RequestId,
    approval_id: &ApprovalId,
    binding: &CoreApprovalBinding,
    reason: &str,
) -> String {
    format!(
        r#"{{"request_id":"{}","approval_id":"{}","attempt_id":"{}","reason":"{reason}"}}"#,
        request_id.as_str(),
        approval_id.as_str(),
        binding.attempt_id.as_str()
    )
}

/// The approval id of a request; deterministic so a retry can find it without a ledger read.
fn approval_id(request_id: &RequestId) -> String {
    format!("evolution-{}", request_id.as_str())
}

/// A refusal whose Worktree could not be restored: the audit keeps the original reason and
/// the outcome tells the operator to inspect the retained Worktree.
fn discarded_failed(outcome: CoreOutcome) -> CoreOutcome {
    match outcome {
        CoreOutcome::Rejected { reason } => CoreOutcome::Rejected {
            reason: format!("{reason}{DISCARD_FAILED_SUFFIX}"),
        },
        CoreOutcome::Cancelled => CoreOutcome::Failed {
            reason: format!("cancelled{DISCARD_FAILED_SUFFIX}"),
        },
        other => other,
    }
}

fn status_conflict(request_id: &RequestId, status: EvolutionStatus) -> EvolutionCoreError {
    StorageError::Conflict {
        resource: format!(
            "evolution request {} in status {}",
            request_id.as_str(),
            status.as_str()
        ),
    }
    .into()
}

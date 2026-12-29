// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Child-Task orchestration contracts (RFC 0006 §2.1–2.4).
//!
//! These Ports carry the lineage, dispatch, quota, inbox and standing-authorization records
//! between the runtime orchestrator and the storage adapter. Every method that writes is one
//! `BEGIN IMMEDIATE` transaction in the adapter; the runtime never holds a transaction handle
//! (spec §4.6).

use async_trait::async_trait;

use crate::contracts::agent_spec::AgentSpec;
use crate::contracts::errors::StorageError;
use crate::contracts::models::{AttemptId, OperationId, TaskId};
use crate::contracts::ports::OperationOutcome;

/// Flat purpose set of a child Task (RFC §2.3). Purposes are not ordered: `review` and
/// `explore` deny every write-class tool at the governance boundary, and no bundle may claim
/// a "narrower" purpose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Purpose {
    /// May mutate the worktree.
    Implement,
    /// Read-only review of a snapshot.
    Review,
    /// Read-only exploration.
    Explore,
    /// Read-only search.
    Search,
}

impl Purpose {
    /// Every purpose, in the order used by validation error messages.
    pub const ALL: [Self; 4] = [Self::Implement, Self::Review, Self::Explore, Self::Search];

    /// Stable string form used by persistence and the `sys_*` tools.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Implement => "implement",
            Self::Review => "review",
            Self::Explore => "explore",
            Self::Search => "search",
        }
    }

    /// Parses the stable string form; any other value (including a claimed "narrower"
    /// purpose) is invalid.
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|purpose| purpose.as_str() == value)
    }

    /// Whether this purpose permits write-class tools. Only `implement` does.
    pub const fn is_read_only(self) -> bool {
        !matches!(self, Self::Implement)
    }
}

/// A child Task with its lineage (RFC D2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubTaskLineage {
    /// Child Task identity.
    pub task_id: TaskId,
    /// Parent that dispatched the child.
    pub parent_task_id: TaskId,
    /// Parent Attempt that owns the dispatch (quota and wake are keyed on it).
    pub parent_attempt_id: AttemptId,
    /// Top-level Task of the tree.
    pub root_task_id: TaskId,
    /// Unique slot title within the parent.
    pub title: String,
    /// Agent spec id the child runs as; an addressing filter, not part of the slot key.
    pub agent: String,
    /// Purpose of the child.
    pub purpose: Purpose,
    /// Snapshot digest the child was dispatched against.
    pub snapshot_hash: String,
    /// Message (prompt) handed to the child by `sys_session_send`.
    pub prompt: String,
}

/// Outcome of creating a child Task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateChildOutcome {
    /// A new child Task was created.
    Created(SubTaskLineage),
    /// The slot already exists: the caller starts a new Attempt of the same child Task.
    Existing(SubTaskLineage),
}

/// Request to create (or re-enter) one child Task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateChildRequest {
    /// Lineage to persist when the slot is free.
    pub lineage: SubTaskLineage,
    /// `max_dispatches_per_turn` of the parent Attempt.
    pub quota_limit: u32,
    /// Epoch-millisecond commit timestamp.
    pub timestamp_millis: u64,
}

/// Inputs to a dispatch. Only the repository can issue its identity and fence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchRequest {
    /// Parent Task and owner of the operation.
    pub parent_task_id: TaskId,
    /// Parent Attempt that owns the dispatch.
    pub parent_attempt_id: AttemptId,
    /// Child Task to reserve.
    pub child_task_id: TaskId,
    /// Session the child runs in.
    pub session_id: String,
    /// Engine the child runs on.
    pub engine_id: String,
    /// Dispatch limit of the parent Attempt.
    pub quota_limit: u32,
    /// Observation time only. It does not order dispatches.
    pub timestamp_millis: u64,
}

/// Dispatch record committed before the worker starts (RFC §2.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchRecord {
    /// Operation row that carries the `Executing` side-effect record.
    pub operation_id: OperationId,
    /// Parent Task.
    pub parent_task_id: TaskId,
    /// Parent Attempt that owns the dispatch.
    pub parent_attempt_id: AttemptId,
    /// Child Task being dispatched.
    pub child_task_id: TaskId,
    /// Session the child runs in.
    pub session_id: String,
    /// Engine the child runs on.
    pub engine_id: String,
    /// Strictly increasing per child. Data-plane writes must match the current token.
    pub fencing_token: u64,
    /// Per-parent causal sequence of this dispatch.
    pub seq: u64,
}

/// Result of a dispatch reservation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchReservation {
    /// The committed dispatch record.
    pub dispatch: DispatchRecord,
    /// Dispatches used / limit of the parent Attempt after this reservation.
    pub quota_used: u32,
    /// Quota limit of the parent Attempt.
    pub quota_limit: u32,
}

/// Why a child creation was refused by the orchestration rules (as opposed to a storage
/// fault). Typed so callers never match on message text.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum CreateChildRefusal {
    /// The parent Attempt exhausted its dispatch quota.
    #[error("dispatch quota exhausted: {used}/{limit} used")]
    QuotaExhausted {
        /// Dispatches already used.
        used: u32,
        /// Limit of the parent Attempt.
        limit: u32,
    },
    /// The parent Task is not `Running`.
    #[error("parent task is not Running")]
    ParentNotRunning,
    /// Persistence failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
}

/// Why a dispatch was refused.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum DispatchRefusal {
    /// Persistence failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// The parent Attempt exhausted its dispatch quota.
    #[error("dispatch quota exhausted: {used}/{limit} used")]
    QuotaExhausted {
        /// Dispatches already used.
        used: u32,
        /// Limit of the parent Attempt.
        limit: u32,
    },
    /// A previous Attempt of the child is still alive (RFC §2.2 two-plane rule).
    #[error("child {child_task_id} is busy: a previous Attempt is still alive")]
    Busy {
        /// Child Task that still has a live Attempt.
        child_task_id: TaskId,
    },
    /// The parent Task is not `Running` under the given Attempt.
    #[error("parent is not Running")]
    ParentNotRunning,
}

/// Lineage, dispatch and quota persistence (RFC §2.1–§2.2).
#[async_trait]
pub trait SubTaskRepository: Send + Sync {
    /// Resolves the `(parent_task_id, title)` slot and creates the child Task when free.
    ///
    /// One `BEGIN IMMEDIATE` transaction: quota check + decrement (per parent Attempt) and
    /// child creation commit together, or nothing does. `agent` is not part of the key: a
    /// same-title child under a different agent returns the existing slot, never a second
    /// child.
    async fn create_child(
        &self,
        request: CreateChildRequest,
    ) -> Result<CreateChildOutcome, CreateChildRefusal>;

    /// Reads the lineage of one child Task.
    async fn lineage(&self, child_task_id: &TaskId)
    -> Result<Option<SubTaskLineage>, StorageError>;

    /// Children of one parent, in creation order.
    async fn children(&self, parent_task_id: &TaskId) -> Result<Vec<SubTaskLineage>, StorageError>;

    /// Dispatches used and limit of one parent Attempt.
    async fn quota_used(
        &self,
        parent_task_id: &TaskId,
        parent_attempt_id: &AttemptId,
    ) -> Result<u32, StorageError>;

    /// Reserves a dispatch: `operations(Executing)` + the dispatch mapping + the per-parent
    /// sequence commit in one `BEGIN IMMEDIATE` transaction, before the worker starts.
    /// Allocate the next per-child fence and operation ID in that transaction.
    /// A live Attempt or an exhausted fence must prevent a new launch.
    async fn reserve_dispatch(
        &self,
        request: DispatchRequest,
    ) -> Result<DispatchReservation, DispatchRefusal>;

    /// The newest dispatch of one child Task, or `None` when it was never dispatched.
    async fn latest_dispatch(
        &self,
        child_task_id: &TaskId,
    ) -> Result<Option<DispatchRecord>, StorageError>;

    /// Dispatches of one parent ordered by causal sequence.
    async fn dispatches(
        &self,
        parent_task_id: &TaskId,
    ) -> Result<Vec<DispatchRecord>, StorageError>;

    /// The dispatch that owns one operation row.
    async fn dispatch_by_operation(
        &self,
        operation_id: &OperationId,
    ) -> Result<Option<DispatchRecord>, StorageError>;

    /// Completes one dispatch under its fencing token (RFC §2.2 data plane).
    ///
    /// One `BEGIN IMMEDIATE` transaction conditional on `operation_id` **and**
    /// `fencing_token`: a stale token, or an operation that is no longer `Executing`, changes
    /// nothing and returns [`FencedWrite::Rejected`]. Acr↔Llm rebinding issues a new token, so
    /// credentials of the old binding can never write through this path.
    async fn complete_dispatch(
        &self,
        operation_id: &OperationId,
        fencing_token: u64,
        outcome: OperationOutcome,
        timestamp_millis: u64,
    ) -> Result<FencedWrite, StorageError>;

    /// Records the spawn evidence of one worker under its fencing token.
    ///
    /// Fenced like [SubTaskRepository::complete_dispatch]: the token must be the current
    /// one and the operation must still be Executing; after restart reconciliation moved the
    /// operation to Unknown, a late worker cannot overwrite the recorded evidence.
    /// Within a dispatch, reject older observations and incompatible writes for
    /// the same millisecond. Repeating an identical observation is idempotent.
    async fn record_worker_evidence(
        &self,
        operation_id: &OperationId,
        fencing_token: u64,
        evidence: ProcessEvidence,
    ) -> Result<FencedWrite, StorageError>;
}

/// Outcome of a fencing-checked write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FencedWrite {
    /// The write committed under the current token.
    Committed,
    /// The token was stale or the operation was no longer `Executing`; nothing changed.
    Rejected,
}

/// One inbox entry of a parent Task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxEntry {
    /// Parent Task that owns the inbox.
    pub parent_task_id: TaskId,
    /// Idempotency key of the delivery.
    pub key: String,
    /// Child the entry is about.
    pub child_task_id: TaskId,
    /// Entry kind.
    pub kind: InboxKind,
    /// Causal sequence of the write that produced the entry.
    pub seq: u64,
    /// When the parent consumed it, when consumed.
    pub consumed_at_millis: Option<u64>,
}

/// Kind of an inbox entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxKind {
    /// Child completed.
    Completed,
    /// Child failed.
    Failed,
    /// Child needs a human; does not wake the parent.
    NeedsHumanCheck,
    /// Recovery or orchestration notice (for example a crashed dispatch).
    Notice,
}

impl InboxKind {
    /// Stable string form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::NeedsHumanCheck => "needs_human_check",
            Self::Notice => "notice",
        }
    }

    /// Parses the stable string form.
    pub fn parse(value: &str) -> Option<Self> {
        [
            Self::Completed,
            Self::Failed,
            Self::NeedsHumanCheck,
            Self::Notice,
        ]
        .into_iter()
        .find(|kind| kind.as_str() == value)
    }

    /// Whether this entry wakes a parked parent. `NeedsHumanCheck` and `Notice` do not.
    pub const fn wakes_parent(self) -> bool {
        matches!(self, Self::Completed | Self::Failed)
    }
}

/// Request to deliver one entry to a parent inbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxDelivery {
    /// Parent Task.
    pub parent_task_id: TaskId,
    /// Deduplication key, scoped to the parent.
    pub key: String,
    /// Child the entry is about.
    pub child_task_id: TaskId,
    /// Entry kind.
    pub kind: InboxKind,
    /// Epoch-millisecond commit timestamp.
    pub timestamp_millis: u64,
}

/// Whether a delivery produced a new entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// A new entry was written.
    Delivered,
    /// The `(parent, key)` pair was already delivered; nothing changed.
    Duplicate,
}

/// Parent inbox read model (RFC §2.1, §2.4).
#[async_trait]
pub trait AgentInbox: Send + Sync {
    /// Delivers one entry, deduplicated by `(parent_task_id, key)`.
    async fn deliver(&self, delivery: InboxDelivery) -> Result<DeliveryOutcome, StorageError>;

    /// Record a child outcome and wake the current parked attempt if eligible (RFC 0006 §2.1).
    /// Deduplication, the wake and its Outbox event must commit together. Returns true
    /// only for a newly committed wake.
    async fn deliver_and_wake(&self, delivery: InboxDelivery) -> Result<bool, StorageError>;

    /// Unconsumed entries of one parent in causal order.
    async fn unread(&self, parent_task_id: &TaskId) -> Result<Vec<InboxEntry>, StorageError>;

    /// Marks entries consumed; a consumed entry is never re-enqueued.
    async fn consume(
        &self,
        parent_task_id: &TaskId,
        keys: &[String],
        consumed_at_millis: u64,
    ) -> Result<usize, StorageError>;
}

/// A parent parked in `WaitingChildren` with its persisted wait deadline (RFC §2.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParentWait {
    /// Parked parent Task.
    pub parent_task_id: TaskId,
    /// Parent Attempt that owns the wait.
    pub parent_attempt_id: AttemptId,
    /// Persisted wall-clock deadline; it survives restart and is never reset.
    pub deadline_millis: u64,
}

/// Why the parent was parked, or why parking was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParkOutcome {
    /// The parent entered `WaitingChildren` and released its locks.
    Parked,
    /// The parent already has a live wait for this Attempt (idempotent re-entry).
    AlreadyParked,
    /// The parent is not `Running`; nothing changed.
    NotRunning,
}

/// Result of a wake attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeOutcome {
    /// The parent moved to `Queued` and reacquires its locks there.
    Woken,
    /// The batch was already woken for this Attempt (coalesced); nothing changed.
    AlreadyWoken,
    /// The parent is not parked; nothing changed.
    NotParked,
}

/// Result of a timeout attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimeoutOutcome {
    /// The parent moved to `NeedsHumanCheck` (timeout wins for the parent only).
    TimedOut,
    /// The parent is not parked under this Attempt; nothing changed.
    NotParked,
    /// The persisted deadline has not passed yet.
    Pending,
}

/// Parent parking, coalesced wake and wait timeout (RFC §2.1, §2.4, §3.3).
///
/// Every method is one `BEGIN IMMEDIATE` transaction that re-reads the parent's current
/// status inside the transaction and makes the transition conditional on it (compare-and-set
/// on `status`). A second writer therefore observes the first one's result.
#[async_trait]
pub trait ParentWaitRepository: Send + Sync {
    /// Parks a `Running` parent: moves it to `WaitingChildren`, releases its locks and
    /// persists the deadline.
    async fn park(
        &self,
        wait: ParentWait,
        timestamp_millis: u64,
    ) -> Result<ParkOutcome, StorageError>;

    /// Reads the live wait of one parent Task.
    async fn wait(&self, parent_task_id: &TaskId) -> Result<Option<ParentWait>, StorageError>;

    /// Wakes a parked parent once per `(parent_task_id, parent_attempt_id)`.
    async fn wake(
        &self,
        parent_task_id: &TaskId,
        parent_attempt_id: &AttemptId,
        timestamp_millis: u64,
    ) -> Result<WakeOutcome, StorageError>;

    /// Parks whose deadline has passed at `now_millis`.
    async fn expired(&self, now_millis: u64) -> Result<Vec<ParentWait>, StorageError>;

    /// Moves a parked parent whose deadline passed to `NeedsHumanCheck`.
    async fn time_out(
        &self,
        parent_task_id: &TaskId,
        now_millis: u64,
    ) -> Result<TimeoutOutcome, StorageError>;

    /// Parents still parked at restart (reconciliation anomaly).
    async fn parked_at_restart(&self) -> Result<Vec<ParentWait>, StorageError>;
}

/// A standing authorization bound to one Task/Attempt (RFC §2.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandingAuthorization {
    /// Task the grant belongs to.
    pub task_id: TaskId,
    /// Attempt the grant belongs to.
    pub attempt_id: AttemptId,
    /// Principal the grant is issued to.
    pub principal: String,
    /// Harness plugin id the grant is bound to.
    pub harness_id: String,
    /// Flat purpose of the grant.
    pub purpose: Purpose,
    /// Exact tool set, as a canonical JSON array of normalized tool names.
    pub tool_set: String,
    /// Epoch-millisecond expiry.
    pub expires_at_millis: u64,
}

/// Result of binding a standing authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorizationOutcome {
    /// The bundle tightened or kept the stored grant.
    Bound,
    /// No grant existed; the bundle became the stored grant.
    Created,
}

/// Why a bundle was rejected.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum AuthorizationRefusal {
    /// Persistence failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// The bundle widens the tool set, purpose or TTL. Bundles only tighten.
    #[error("bundle widens {field}: bundles only tighten")]
    Widens {
        /// Which field widened.
        field: &'static str,
    },
    /// The bundle is bound to a different principal or harness than the stored grant.
    #[error("bundle principal or harness does not match the stored grant")]
    Mismatch,
}

/// Result of checking a tool call against the standing authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorizationDecision {
    /// The call is inside the stored grant.
    Allowed,
    /// The call is outside the stored grant or the grant is revoked / expired.
    Denied {
        /// Why it was denied.
        reason: &'static str,
    },
}

/// Standing-authorization store (RFC §2.3).
#[async_trait]
pub trait StandingAuthorizationStore: Send + Sync {
    /// Binds a bundle to one Task/Attempt; only tightening bundles are accepted.
    async fn bind(
        &self,
        bundle: StandingAuthorization,
    ) -> Result<AuthorizationOutcome, AuthorizationRefusal>;

    /// Loads the stored grant.
    async fn get(
        &self,
        task_id: &TaskId,
        attempt_id: &AttemptId,
    ) -> Result<Option<StandingAuthorization>, StorageError>;

    /// Revokes the grant; unconsumed tickets become invalid at their next checkpoint.
    async fn revoke(
        &self,
        task_id: &TaskId,
        attempt_id: &AttemptId,
        revoked_at_millis: u64,
    ) -> Result<(), StorageError>;

    /// Decides one tool call against the stored grant at `now_millis`.
    async fn decide(
        &self,
        task_id: &TaskId,
        attempt_id: &AttemptId,
        purpose: Purpose,
        tool: &str,
        write_class: bool,
        now_millis: u64,
    ) -> Result<AuthorizationDecision, StorageError>;
}

/// Resolves an agent name to the spec a child runs as (RFC 0006 §2.1).
pub trait AgentResolver: Send + Sync {
    /// The spec of `agent`, or `None` when no such peer is declared.
    fn resolve(&self, agent: &str) -> Option<AgentSpec>;

    /// Whether the root agent may call `sys_session_create` (RFC §1.1: `spawn: true`
    /// registers the tool). `spawn` is a root-only field, so this is a property of the
    /// caller's directory, never of the peer being started.
    fn root_may_spawn(&self) -> bool {
        false
    }

    /// Every declared agent, ordered by name.
    ///
    /// Read-only directory view backing `sys_session_get_info`. The default returns nothing,
    /// so a resolver that only answers by name keeps working.
    fn list(&self) -> Vec<AgentSpec> {
        Vec::new()
    }
}

/// A child Task's own Git worktree (RFC 0006 §2.6 item 1 / D6).
///
/// The dispatch layer allocates the worktree, idempotently per child Task: the same Task always
/// resolves to the same directory and branch. Removal is allowed only after the worker's whole
/// process tree is confirmed stopped (C-18); a caller that cannot prove the stop must not call
/// [`Self::remove`].
#[async_trait]
pub trait ChildWorktrees: Send + Sync {
    /// The absolute path of the child's worktree, creating it at `head` when it does not exist.
    async fn ensure(
        &self,
        child_task_id: &TaskId,
        head: Option<&str>,
    ) -> Result<String, StorageError>;

    /// Whether a worktree exists for the child (recorded in this process's allocation).
    async fn exists(&self, child_task_id: &TaskId) -> Result<bool, StorageError>;

    /// Removes the child's worktree. Refused while the worktree has uncommitted changes.
    async fn remove(&self, child_task_id: &TaskId) -> Result<(), StorageError>;

    /// The current Git state of the child's worktree (Drift Check input); an error when no
    /// worktree is allocated.
    async fn state_of(
        &self,
        child_task_id: &TaskId,
    ) -> Result<crate::contracts::ports::WorktreeSnapshot, StorageError>;
}

/// Launches and terminates the local worker process of a child Task (RFC 0006 §2.2, C-18).
///
/// Only the launcher knows the process identity: the runtime records what it returns and never
/// guesses a PID. `terminate` only requests the stop; whether the tree is really gone is decided
/// by [`ProcessStopEvidence`] afterwards, never by the return value of `terminate`.
#[async_trait]
pub trait WorkerLauncher: Send + Sync {
    /// The launcher command of the harness a child runs as, or `None` when unknown.
    fn command_of(&self, harness_id: &str) -> Option<LaunchCommand>;

    /// Spawns the worker in `workdir` with a cleared environment and records its identity.
    async fn launch(
        &self,
        command: &LaunchCommand,
        workdir: &str,
    ) -> Result<LaunchedWorker, StorageError>;

    /// Requests the stop of the worker's whole process tree.
    async fn terminate(&self, worker: &LaunchedWorker) -> Result<(), StorageError>;
}

/// The resolved launcher of a harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchCommand {
    /// Executable, resolved to an absolute path.
    pub executable: String,
    /// Arguments of the executable.
    pub arguments: Vec<String>,
    /// Host variables copied into the child, by name.
    pub env_allowlist: Vec<String>,
    /// Model vendor the harness serves (RFC 0006 D7); `None` when the registry does not say.
    pub vendor: Option<String>,
}

/// Identity of one spawned worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchedWorker {
    /// Process id of the direct child.
    pub pid: u32,
    /// Platform-tagged start identity used for PID-reuse detection (C-18).
    pub process_start: String,
}

/// Durable record of which worktree a child Task was allocated (migration `0018`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeRecord {
    /// Absolute worktree path.
    pub path: String,
    /// Branch checked out in the worktree.
    pub branch: String,
}

/// Persistence of [`WorktreeRecord`], one row per child Task.
#[async_trait]
pub trait WorktreeRecordStore: Send + Sync {
    /// The recorded allocation of one child Task.
    async fn get(&self, child_task_id: &TaskId) -> Result<Option<WorktreeRecord>, StorageError>;

    /// Records the allocation; an existing record for the child is never overwritten.
    async fn insert(
        &self,
        child_task_id: &TaskId,
        record: WorktreeRecord,
        base_commit: &str,
        timestamp_millis: u64,
    ) -> Result<(), StorageError>;

    /// Deletes the record. Only called after the worktree was removed.
    async fn delete(&self, child_task_id: &TaskId) -> Result<(), StorageError>;
}

/// An immutable review snapshot of one Task's worktree (RFC 0006 §2.6 item 2, C-13).
///
/// The snapshot is a detached worktree at the implementer's `HEAD` when the review starts. A
/// reviewer works in it, never in the implementer's worktree, so later edits cannot change
/// what is under review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewSnapshot {
    /// Snapshot identifier, unique per creation.
    pub snapshot_id: String,
    /// Implementer Task the snapshot was taken from.
    pub task_id: TaskId,
    /// Commit the snapshot is pinned to.
    pub commit_sha: String,
    /// SHA-256 of the diff against the snapshot's base commit.
    pub diff_digest: String,
    /// Commit the diff is taken against.
    pub base_commit: String,
    /// Absolute path of the detached reviewer worktree.
    pub worktree_path: String,
    /// Model vendor of the implementer (RFC D7).
    pub implementer_vendor: Option<String>,
}

/// The result a reviewer binds to one snapshot (RFC 0006 §2.6 item 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewResult {
    /// Snapshot the result is about.
    pub snapshot_id: String,
    /// Commit the reviewer saw; must equal the snapshot's `commit_sha`.
    pub commit_sha: String,
    /// Diff digest the reviewer saw; must equal the snapshot's `diff_digest`.
    pub diff_digest: String,
    /// Engine the reviewer ran on.
    pub reviewer_engine_id: String,
    /// Model vendor of the reviewer (RFC D7).
    pub reviewer_vendor: Option<String>,
    /// Whether the change is accepted.
    pub accepted: bool,
    /// Operator who released the same-vendor warning, when one was required.
    pub vendor_release_by: Option<String>,
}

/// Why a review result was not applied.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReviewRefusal {
    /// Persistence failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// No snapshot exists under that id.
    #[error("review snapshot `{0}` does not exist")]
    UnknownSnapshot(String),
    /// The result describes another commit or diff than the snapshot: it is stale and must
    /// not be applied to the version under review.
    #[error("review result does not match snapshot `{snapshot_id}` (commit or diff changed)")]
    StaleResult {
        /// Snapshot the result was bound to.
        snapshot_id: String,
    },
    /// The implementer's worktree moved on after the snapshot; the result applies to the old
    /// version only.
    #[error("implementer worktree changed after snapshot `{0}`")]
    ImplementerMovedOn(String),
    /// Reviewer and implementer run on the same model vendor: the operator must release it.
    #[error("same model vendor `{vendor}` reviewed itself; operator release required")]
    VendorReleaseRequired {
        /// The shared vendor.
        vendor: String,
    },
    /// A result was already bound to this snapshot.
    #[error("snapshot `{0}` already has a review result")]
    AlreadyReviewed(String),
}

/// Persistence of review snapshots and their bound results (migration `0019`).
#[async_trait]
pub trait ReviewSnapshotRepository: Send + Sync {
    /// Records a new snapshot.
    async fn create(&self, snapshot: ReviewSnapshot) -> Result<(), StorageError>;

    /// Loads one snapshot.
    async fn get(&self, snapshot_id: &str) -> Result<Option<ReviewSnapshot>, StorageError>;

    /// The newest snapshot of one Task.
    async fn latest_of_task(
        &self,
        task_id: &TaskId,
    ) -> Result<Option<ReviewSnapshot>, StorageError>;

    /// Binds one result to its snapshot; a second result for a snapshot is refused.
    async fn bind(&self, result: ReviewResult) -> Result<(), ReviewRefusal>;

    /// The result bound to one snapshot, when there is one.
    async fn result_of(&self, snapshot_id: &str) -> Result<Option<ReviewResult>, StorageError>;
}

/// Creates immutable review snapshots of a Task worktree (RFC 0006 §2.6 item 2).
#[async_trait]
pub trait ReviewSnapshots: Send + Sync {
    /// The `HEAD` commit of a worktree, or an error when it is not a Git worktree.
    async fn head_of(&self, workdir: &str) -> Result<String, StorageError>;

    /// Creates a detached worktree of `task_id`'s worktree at its current `HEAD` and returns
    /// the snapshot identity (commit, diff digest against `base`).
    async fn snapshot(
        &self,
        task_id: &TaskId,
        workdir: &str,
        base: &str,
    ) -> Result<ReviewSnapshot, StorageError>;
}

/// The worktree state and ledger position a child started from (RFC 0006 §2.6 item 4, C-14).
///
/// Recorded after the worktree is allocated and before the worker runs, so every later
/// comparison is against a state the worker could not have influenced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeBaseline {
    /// Child Task.
    pub task_id: TaskId,
    /// `HEAD` at baseline time.
    pub head: String,
    /// State digest at baseline time.
    pub state_hash: String,
    /// `operations` rows the child owned at baseline time.
    pub operation_count: u64,
}

/// Persistence of worktree baselines (migration `0020`).
#[async_trait]
pub trait WorktreeBaselineRepository: Send + Sync {
    /// The baseline of one child Task.
    async fn get(&self, task_id: &TaskId) -> Result<Option<WorktreeBaseline>, StorageError>;

    /// Records or replaces the baseline of one child Task.
    async fn put(
        &self,
        baseline: WorktreeBaseline,
        timestamp_millis: u64,
    ) -> Result<(), StorageError>;

    /// Number of `operations` rows a Task owns.
    async fn operation_count(&self, task_id: &TaskId) -> Result<u64, StorageError>;
}

/// Outcome of a Drift Check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriftVerdict {
    /// No baseline: the child was never dispatched, so there is nothing to compare.
    NoBaseline,
    /// The worktree is exactly the baseline.
    Unchanged,
    /// The worktree moved on under a governed tool call that is in the ledger.
    Ledgered,
    /// The worktree changed without any ledgered call covering it: uncommitted edits, or a
    /// new commit made while the child ran no governed tool. The flow is blocked.
    UnledgeredChanges {
        /// `HEAD` observed at check time.
        head: String,
        /// Whether the change is committed (`false`) or still in the working tree (`true`).
        uncommitted: bool,
    },
}

/// Process-stop evidence for one local worker (RFC §3.3, C-18).
///
/// Scope: local workers only — processes octog spawns on the same host. Remote-worker
/// termination proof is out of scope in Phase 23. The identity is an opaque, platform-tagged
/// start marker compared only for equality (Linux: boot id + process start time; Windows:
/// process creation date), so a reused PID never matches the recorded worker. Descendant
/// identities are collected while the worker runs (periodic snapshots), so a process that was
/// reparented before the stop request is still tracked; a descendant that escaped the snapshot
/// between two collections (for example via `setsid` on Unix) cannot be seen, which the
/// implementing step may narrow with a child subreaper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessEvidence {
    /// Operation the worker runs under.
    pub operation_id: OperationId,
    /// Worker PID recorded at spawn.
    pub pid: u32,
    /// Platform-tagged start identity recorded at spawn, compared only for equality
    /// (PID reuse detection). Empty means the worker died before its handle was recorded;
    /// such a worker has no identity and its stop is unconfirmed, never confirmed.
    pub process_start: String,
    /// Process-tree snapshot recorded at spawn, as a canonical JSON array of `pid:start` pairs.
    /// Refreshed while the worker runs so descendants spawned later are covered.
    pub tree_snapshot: String,
    /// Epoch-millisecond time the evidence was recorded.
    pub recorded_at_millis: u64,
}

/// Verdict of a stop-evidence check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopVerdict {
    /// The whole tree is confirmed gone by PID + start identity: no tracked process is
    /// present with its recorded identity, no new descendant of one exists, and on Unix
    /// the process group is empty.
    Confirmed,
    /// Part of the tree is still alive. A partially alive tree is alive, never stopped.
    Alive,
    /// Evidence is missing or ambiguous: the recorded identity is empty, a probe failed or
    /// timed out, or the root identity was reused before the descendants were known. Treated
    /// exactly like [`StopVerdict::Alive`] for gating: only a probe fault distinguishes it,
    /// and neither state authorizes reclamation.
    Unconfirmed,
}

/// Why a stop-evidence check returned its verdict (C-18 reporting contract).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopVerdictReason {
    /// Every recorded `(pid, start identity)` pair is gone.
    TreeGone,
    /// A tracked process was found alive with its recorded identity.
    TrackedProcessAlive {
        /// The PID found alive with its recorded identity.
        pid: u32,
    },
    /// The recorded identity is empty: the worker died before its handle was recorded.
    NoIdentity,
    /// A probe call failed or timed out; the tree state is unknown.
    ProbeFault,
    /// The root identity was reused before the descendants were known.
    RootIdentityReused,
}

impl StopVerdictReason {
    /// The verdict this reason belongs to.
    #[must_use]
    pub fn verdict(&self) -> StopVerdict {
        match self {
            Self::TreeGone => StopVerdict::Confirmed,
            Self::TrackedProcessAlive { .. } => StopVerdict::Alive,
            Self::NoIdentity | Self::ProbeFault | Self::RootIdentityReused => {
                StopVerdict::Unconfirmed
            }
        }
    }
}

/// Stop-evidence store and probe (RFC §3.3). Scope: local workers only.
#[async_trait]
pub trait ProcessStopEvidence: Send + Sync {
    /// Loads the recorded evidence of one child worker.
    async fn evidence(
        &self,
        child_task_id: &TaskId,
    ) -> Result<Option<ProcessEvidence>, StorageError>;

    /// Probes exactly the identities in this snapshot, without reloading the child.
    /// An adapter unable to probe a fixed snapshot cannot authorize cancellation.
    async fn probe_snapshot(&self, _snapshot: &ProcessEvidence) -> StopVerdictReason {
        StopVerdictReason::ProbeFault
    }

    /// Probes the live process table: confirmed only when every `(pid, start identity)` pair
    /// of the recorded tree is gone. A reused PID does not count as stopped.
    ///
    /// Never evidence of a stop: a cancel request, its acknowledgement, a timeout, the exit
    /// status of a kill command, or a reused PID on its own. Only [`StopVerdict::Confirmed`]
    /// authorizes writing the terminal state, deleting the worktree and releasing locks and
    /// tickets; [`StopVerdict::Alive`] and [`StopVerdict::Unconfirmed`] keep the child's
    /// execution operation `Executing` and move the Task to `NeedsHumanCheck`.
    async fn is_stopped(&self, child_task_id: &TaskId) -> Result<StopVerdict, StorageError>;

    /// The same probe with the machine-readable reason for the verdict (C-18 reporting).
    async fn verdict_reason(
        &self,
        child_task_id: &TaskId,
    ) -> Result<StopVerdictReason, StorageError>;
}

/// Error of the `sys_*` orchestration tools.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum OrchestrationError {
    /// The request violates an orchestration invariant.
    #[error("orchestration request rejected: {reason}")]
    Rejected {
        /// Why it was rejected.
        reason: String,
    },
    /// The dispatch quota of the parent Attempt is exhausted.
    #[error("dispatch quota exhausted: {used}/{limit} used")]
    QuotaExhausted {
        /// Dispatches used.
        used: u32,
        /// Limit.
        limit: u32,
    },
    /// A previous Attempt of the child is still alive.
    #[error("child {child_task_id} is busy: a previous Attempt is still alive")]
    Busy {
        /// Child Task.
        child_task_id: String,
    },
    /// Persistence failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn purpose_is_a_flat_set() {
        for purpose in Purpose::ALL {
            assert_eq!(Purpose::parse(purpose.as_str()), Some(purpose));
            assert_eq!(purpose.is_read_only(), purpose != Purpose::Implement);
        }
        assert_eq!(Purpose::parse("narrower-review"), None);
        assert_eq!(Purpose::parse(""), None);
    }

    #[test]
    fn only_terminal_child_outcomes_wake_the_parent() {
        assert!(InboxKind::Completed.wakes_parent());
        assert!(InboxKind::Failed.wakes_parent());
        assert!(!InboxKind::NeedsHumanCheck.wakes_parent());
        assert!(!InboxKind::Notice.wakes_parent());
        for kind in [
            InboxKind::Completed,
            InboxKind::Failed,
            InboxKind::NeedsHumanCheck,
            InboxKind::Notice,
        ] {
            assert_eq!(InboxKind::parse(kind.as_str()), Some(kind));
        }
    }
}

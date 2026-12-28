// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Ports: the core's only interface surface towards infrastructure.
//!
//! Constraints (spec §4.6):
//!
//! - parameters and return values may only use primitive types, domain enums/newtypes,
//!   domain errors and `Result`;
//! - no `sqlx`, `rusqlite`, `reqwest`, `rmcp` or `agent_client_protocol` types;
//! - no transaction handle may be passed in or returned; when "same transaction" semantics
//!   are required, the adapter guarantees them inside its own implementation.
//!
//! `octog-archcheck` enforces the first two mechanically rather than relying on reviewer
//! discipline.

use async_trait::async_trait;
use tokio::sync::mpsc;

use super::errors::{
    AgentError, ApprovalError, LockError, MemoryError, OperationRetentionError,
    OperationReviewError, PermissionError, StorageError, ToolError,
};
use super::events::AgentEvent;
use super::memory::{MemoryHit, MemoryRecord, MemoryWrite};
use super::models::{
    ApprovalId, AttemptId, EffortTier, OperationId, OperationRetentionAction,
    OperationRetentionWindowOrigin, OperationReviewEvidenceType, OperationReviewId,
    OperationReviewOutcome, RetentionExecutionAttemptId, RetentionExecutionOutcome, TaskId,
    TaskStatus, Track,
};
pub use super::monitoring::{ResourceLeaseStatus, RuntimeSnapshot, RuntimeSnapshotError};
use super::permissions::{PermissionDecision, PermissionRequest};

/// Capability declaration of an MCP server mounted directly into an Engine Session.
///
/// RFC 0006 §2.5 allows only servers that are statically proven read-only and local to be
/// mounted through `SessionOptions.mcp_servers`; anything else must go through the governed
/// MCP proxy instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DirectMcpAccess {
    /// A local discovery/query server that performs no writes, remote calls, process spawns or
    /// credential access.
    ReadOnlyLocal,
    /// The server may produce external side effects.
    SideEffecting,
    /// The capability was not proven read-only; treated as side-effecting.
    Unproven,
}

/// One MCP server requested as a direct mount for an Engine Session.
///
/// The declaration is untrusted input: only an explicit [`DirectMcpAccess::ReadOnlyLocal`]
/// survives [`SessionOptions::validate_direct_mcp_mounts`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectMcpServer {
    /// Stable server name used in normalized tool names (`mcp__<server>__<tool>`).
    pub name: String,
    /// Executable launched over stdio.
    pub command: String,
    /// Arguments passed to the executable.
    pub args: Vec<String>,
    /// Declared capability class.
    pub access: DirectMcpAccess,
}

/// Authority of a declarative agent session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRole {
    /// Native tools are denied at the permission boundary.
    Brain,
    /// Governed worker with the assigned workspace.
    Worker,
}

/// Closed set of permission modes admitted by RFC 0006 §2.6.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionMode {
    /// Explicit approval mode on the default-mode bridge.
    Default,
    /// Restrict the session to read-only operations.
    ReadOnly,
    /// Restrict writes to the worker workspace.
    WorkspaceWrite,
}

/// Parameters for creating a Session.
///
/// Phase 0 keeps this to the minimum set. Phase 1 adds fields according to what the official
/// SDK actually offers, but **new fields must be domain or primitive types**; SDK config
/// structs are never forwarded through the contract layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionOptions {
    /// Assigned by the agent compiler. A bridge cannot change the role.
    pub role: SessionRole,
    /// The required permission mode must be acknowledged before admission.
    pub permission_mode: PermissionMode,
    /// Track the Session belongs to.
    pub track: Track,
    /// Working directory (root path visible to the task).
    pub workdir: String,
    /// Initial effort tier.
    pub effort: EffortTier,
    /// Model to use; `None` lets the Engine decide.
    pub model: Option<String>,
    /// MCP servers requested as direct mounts for this Session (RFC 0006 §2.5).
    ///
    /// Only read-only local servers pass [`SessionOptions::validate_direct_mcp_mounts`];
    /// side-effecting servers must go through the governed MCP proxy.
    pub mcp_servers: Vec<DirectMcpServer>,
    /// System prompt for the Session, applied by the Engine (RFC 0006 §1.4 capabilities).
    ///
    /// `None` lets the Engine use its own default. An Engine that cannot apply it ignores the
    /// field; the ACP adapter sends it only when the agent advertises the capability.
    pub system_prompt: Option<SystemPromptSpec>,
    /// Skills to expose to the Session (RFC 0006 F3); slugs of discovered catalog entries.
    pub skills: Vec<super::skills::SkillRef>,
}

/// A system prompt and how it should be combined with the Engine's own instructions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemPromptSpec {
    /// `override` replaces, `append` adds to the Engine's instructions.
    pub mode: SystemPromptMode,
    /// Prompt text.
    pub text: String,
}

/// How a system prompt is combined with the Engine's own instructions (RFC 0006 §1.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemPromptMode {
    /// Replace the Engine's own instructions.
    Override,
    /// Add to the Engine's own instructions.
    Append,
}

impl SystemPromptMode {
    /// Wire name used by the ACP `systemPrompt.mode`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Override => "override",
            Self::Append => "append",
        }
    }
}

impl SessionOptions {
    /// Validate the compiled declaration before spawning and again at the ACP boundary.
    pub fn validate(&self) -> Result<(), AgentError> {
        if self.role == SessionRole::Brain && self.permission_mode == PermissionMode::WorkspaceWrite
        {
            return Err(super::errors::EngineError::Admission(
                super::harness::ReadinessReason::ModeUnsupported,
            )
            .into());
        }
        self.validate_direct_mcp_mounts()
            .map_err(AgentError::Permission)
    }

    /// Rejects every direct MCP mount that is not statically declared read-only and local.
    ///
    /// Fail-closed: `SideEffecting` and `Unproven` servers are rejected at wiring time, before an
    /// Engine Session is created, so a harness can never connect directly to a server that may
    /// perform external side effects (RFC 0006 §2.5 item 2 and item 6).
    pub fn validate_direct_mcp_mounts(&self) -> Result<(), PermissionError> {
        for server in &self.mcp_servers {
            if server.name.trim().is_empty() || server.command.trim().is_empty() {
                return Err(PermissionError::Denied {
                    tool: format!("mcp__{}", server.name),
                    reason: "direct MCP mount requires a non-empty server name and command"
                        .to_string(),
                });
            }
            match server.access {
                DirectMcpAccess::ReadOnlyLocal => {}
                DirectMcpAccess::SideEffecting | DirectMcpAccess::Unproven => {
                    return Err(PermissionError::Denied {
                        tool: format!("mcp__{}__*", server.name),
                        reason: format!(
                            "direct mount of MCP server `{}` is rejected: only statically proven read-only local servers may be mounted through SessionOptions.mcp_servers",
                            server.name
                        ),
                    });
                }
            }
        }
        Ok(())
    }
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            // The default task engine uses explicit approval. A brain is always assigned
            // explicitly at compilation, independently of the engine's aliases.
            role: SessionRole::Worker,
            permission_mode: PermissionMode::Default,
            track: Track::Chat,
            workdir: ".".to_string(),
            effort: EffortTier::Low,
            model: None,
            mcp_servers: Vec::new(),
            system_prompt: None,
            skills: Vec::new(),
        }
    }
}

/// An established Agent Session.
///
/// Lifecycle and concurrency: one Session allows only one active prompt at a time (spec §7.2).
/// The caller (ChatSessionPool / BackgroundTrack) enforces that constraint; the Port does not
/// duplicate it.
#[async_trait]
pub trait AgentSession: Send + Sync {
    /// Session identifier.
    fn session_id(&self) -> &str;

    /// Sends one prompt and streams execution events through `event_tx`.
    ///
    /// The return value is the final text result of that turn. Once `event_tx` is closed the
    /// implementation should stop pushing events.
    ///
    /// **One Session carries one turn at a time** (spec §7.2). A second call while a turn is
    /// running must return `AgentError::SessionBusy` immediately: it must not queue, and it must
    /// not be silently serialized, because a caller that was handed an answer for the wrong prompt
    /// has no way to notice. Sessions are independent of each other and may run concurrently.
    async fn prompt(
        &self,
        input: String,
        event_tx: mpsc::Sender<AgentEvent>,
    ) -> Result<String, AgentError>;

    /// Adjusts the effort tier.
    ///
    /// `Ok(())` means the **Runtime accepted the request**, not that the underlying model
    /// actually reasons at that tier. Engines without dynamic tiers also return `Ok(())` and
    /// ignore the request (spec §2.3).
    async fn set_effort(&self, tier: EffortTier) -> Result<(), AgentError>;

    /// Cancels the current execution. Implementations must propagate cancellation to tool
    /// calls and child processes.
    ///
    /// The scope is the **turn**, not the Session: cancelling while a turn runs ends that turn,
    /// and a later `prompt()` starts fresh. Cancelling an idle Session is a no-op rather than an
    /// error, so the call stays idempotent. Ending the Session itself is [`close`](Self::close).
    async fn cancel(&self) -> Result<(), AgentError>;

    /// Closes the Session and reclaims all of its resources (including the whole child
    /// process tree).
    async fn close(&self) -> Result<(), AgentError>;
}

/// Engine port: creates Sessions and reports its own health.
#[async_trait]
pub trait ExecutionEnginePort: Send + Sync {
    /// Stable Engine identifier, for example `acp:claude` or `llm:openai`.
    fn id(&self) -> &str;

    /// Model vendor this Engine serves (RFC 0006 D7: cross-vendor review uses the model
    /// vendor). Empty means the registry does not declare one; an undeclared vendor is never
    /// treated as "different" from another one.
    fn vendor(&self) -> &str {
        ""
    }

    /// Creates a new Session with the given parameters.
    async fn create_session(
        &self,
        options: SessionOptions,
    ) -> Result<Box<dyn AgentSession>, AgentError>;

    /// Liveness probe: confirms the Engine is currently usable (optionally including
    /// version/protocol fingerprint checks).
    async fn health_check(&self) -> Result<(), AgentError>;

    /// Whether this Engine supports changing the effort tier at runtime.
    ///
    /// Defaults to `false`: callers must treat that as "unsupported", meaning `set_effort`
    /// returns `Ok(())`, logs at debug level and does not interrupt the session. Adapters
    /// only override it to `true` after confirming the capability.
    fn supports_dynamic_effort(&self) -> bool {
        false
    }
}

/// One tool call the model asked for, normalized before it reaches the executor.
///
/// Arguments stay a JSON **string**. `serde_json::Value` would put an unconstrained payload on a
/// Port signature, which spec §4.6 forbids; the adapter that owns the tool parses it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallRequest {
    /// Provider-assigned call id, echoed back in the tool result message.
    pub call_id: String,
    /// Normalized tool name (see `kernel/tool_name.rs`).
    pub normalized_name: String,
    /// Raw arguments as the model produced them.
    pub arguments_json: String,
}

/// Result of one tool call, in the shape the model expects back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallOutcome {
    /// Whether the call succeeded.
    pub ok: bool,
    /// Output as JSON text, already serialized by the executor.
    pub output_json: String,
}

/// Port that executes tool calls produced by an Engine.
///
/// Phase 1 has no tool chain yet (MCP arrives in Phase 2), so the only implementations live in
/// tests. Keeping it a Port now is what makes the loop testable without a real tool stack, and it
/// is the single place a Phase 2 permission check has to be inserted.
#[async_trait]
pub trait ToolExecutor: Send + Sync {
    /// Executes one call.
    ///
    /// Returning `Err(ToolError::Failed)` or `InvalidArguments` does **not** abort the turn: the
    /// caller feeds the failure back to the model as the tool result. Only
    /// [`ToolError::Unavailable`] and a policy denial end the turn.
    async fn execute(&self, request: &ToolCallRequest) -> Result<ToolCallOutcome, ToolError>;
}

/// Permission handler port.
///
/// Every high-risk tool call must pass through it (spec §3.2 item 8). The Port only describes
/// the decision interface, not where policy comes from: policy may live in configuration, the
/// tool registry or human approval.
#[async_trait]
pub trait PermissionHandler: Send + Sync {
    /// Decides on one call request.
    async fn decide(
        &self,
        request: &PermissionRequest,
    ) -> Result<PermissionDecision, PermissionError>;
}

/// One atomic Task state transition plus its ledger and outbox records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskTransition {
    /// Task being moved.
    pub task_id: TaskId,
    /// Status the row must currently have.
    pub from: TaskStatus,
    /// Target status.
    pub to: TaskStatus,
    /// Stable event kind persisted in the ledger.
    pub event_kind: String,
    /// Canonical JSON event payload.
    pub event_payload: String,
    /// Stable outbox event identifier.
    pub outbox_event_id: String,
    /// Outbox topic.
    pub outbox_topic: String,
    /// Epoch-millisecond commit timestamp.
    pub timestamp_millis: u64,
}

/// A persisted Task readable by the runtime task API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRecord {
    /// Task identity.
    pub task_id: TaskId,
    /// Current lifecycle status.
    pub status: TaskStatus,
    /// Epoch-millisecond creation time.
    pub created_at_millis: u64,
    /// Epoch-millisecond last update time.
    pub updated_at_millis: u64,
}

/// Parameters for creating one managed Task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateTaskRequest {
    /// Task identity supplied by the caller.
    pub task_id: TaskId,
    /// Initial lifecycle status.
    pub status: TaskStatus,
    /// Epoch-millisecond creation time.
    pub created_at_millis: u64,
}

/// A Task event with its database-assigned sequence.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct StoredTaskEvent {
    /// Event sequence, monotonically increasing within one Task.
    pub seq: u64,
    /// Stable event kind.
    pub kind: String,
    /// Canonical JSON payload.
    pub payload: String,
}

/// Result of an atomic Task transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommittedTaskTransition {
    /// Sequence assigned to the emitted event.
    pub event_seq: u64,
}

/// The dispatch a cancellation must finish in the same transaction as the Task transition.
///
/// Passing `Some` binds the cancellation to the dispatch's current fencing token and to its
/// Operation being `Executing`, or `Unknown` and unreviewed (startup reconciliation moves every
/// in-flight dispatch there; a confirmed stop may still close it). Either check failing rolls
/// the whole cancellation back. `None` leaves the dispatch untouched: it is for a Task that
/// was never dispatched, or for a cancellation that could not confirm the stop and must keep
/// the `Executing` Operation as evidence. A caller that confirmed the stop of a live dispatch
/// must pass it; `None` is never a way to skip the fence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancellationDispatch {
    /// Operation that reserved the dispatch.
    pub operation_id: OperationId,
    /// Fencing token the dispatch row issued.
    pub fencing_token: u64,
}

/// Result of rechecking a conditional task transition under the write lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskTransitionOutcome {
    /// The task, event and outbox row committed together.
    Committed(CommittedTaskTransition),
    /// The observation no longer matches the task or falls outside the cutoff.
    Stale,
    /// An Unknown operation still needs review before the task can fail.
    BlockedByUnreviewedUnknown,
    /// An Executing operation prevents the task from reaching a terminal state.
    BlockedByExecuting,
}

/// Conditional timeout writes for task stores used by the Watchdog.
#[async_trait]
pub(crate) trait WatchdogRepository: TaskRepository {
    /// Return the next page in (updated_at, created_at, id) order, excluding the pivot.
    async fn stale_page(
        &self,
        cutoff: u64,
        after: Option<&TaskRecord>,
        limit: usize,
    ) -> Result<Vec<TaskRecord>, StorageError>;

    /// Atomically recheck the observed Running row before moving it to Failed.
    /// Distinguish a changed or missing row from an operation blocking the timeout.
    /// Only a committed transition may publish a timeout. Storage failures propagate.
    async fn try_timeout(
        &self,
        transition: TaskTransition,
        observed_updated_at: u64,
        cutoff: u64,
    ) -> Result<TaskTransitionOutcome, StorageError>;
}

/// Phase 4 Task persistence contract.
#[async_trait::async_trait]
pub trait TaskRepository: Send + Sync {
    /// Atomically moves a Task, appends one event and writes one outbox record.
    ///
    /// The implementation must use `BEGIN IMMEDIATE`, conditionally update from `from`, derive
    /// `seq` inside the transaction, and roll back every write on any conflict or constraint
    /// failure.
    async fn commit_transition(
        &self,
        transition: TaskTransition,
    ) -> Result<CommittedTaskTransition, StorageError>;

    /// Commits the outcome of a stop cascade after its initial status check.
    ///
    /// A concurrent child wake may move the parent from WaitingChildren to Queued.
    /// Stores with child orchestration must recheck that wake and any unconfirmed
    /// descendant under the write lock (RFC 0006 §2.4). Other stores use the usual CAS.
    /// When `dispatch` is `Some`, the Task transition, the Operation outcome and the Attempt
    /// close commit together or not at all; a fenced-out dispatch leaves the Task unchanged.
    async fn commit_cancellation(
        &self,
        transition: TaskTransition,
        dispatch: Option<CancellationDispatch>,
    ) -> Result<CommittedTaskTransition, StorageError> {
        if dispatch.is_some() {
            return Err(StorageError::PreconditionFailed {
                reason: "this store cannot finish a dispatch inside a cancellation".into(),
            });
        }
        self.commit_transition(transition).await
    }

    /// Creates a Task with the requested initial status.
    ///
    /// A duplicate id is a storage conflict; implementations must not overwrite an existing
    /// Task or implicitly mutate its status.
    async fn create(&self, task: CreateTaskRequest) -> Result<TaskRecord, StorageError>;

    /// Loads one Task by id.
    async fn get(&self, task_id: &TaskId) -> Result<TaskRecord, StorageError>;

    /// The newest event of a Task, or `None` when it has none.
    ///
    /// Lets a caller that committed a transition but lost the write after it recognize
    /// its own halt on retry. The default reports no event, which keeps such a caller on
    /// its ordinary (transition-first) path.
    async fn latest_event(
        &self,
        task_id: &TaskId,
    ) -> Result<Option<StoredTaskEvent>, StorageError> {
        let _ = task_id;
        Ok(None)
    }

    /// Every event of a Task in sequence order.
    ///
    /// Read-only history for the owning runtime. The default returns no events, so adapters
    /// that do not persist events keep working; adapters that do override it.
    async fn events(&self, task_id: &TaskId) -> Result<Vec<StoredTaskEvent>, StorageError> {
        let _ = task_id;
        Ok(Vec::new())
    }

    /// Lists Tasks ordered by creation time and id.
    async fn list(&self) -> Result<Vec<TaskRecord>, StorageError>;

    /// Session of the Task's Attempt, or `None` when no such Attempt exists.
    ///
    /// Enforcement point for callers that bind a one-shot ticket to a Session: the binding
    /// is validated before any durable record depends on it. The default returns the
    /// Attempt as unknown (`None`); adapters that persist Attempts override it.
    async fn attempt_session(
        &self,
        task_id: &TaskId,
        attempt_id: &AttemptId,
    ) -> Result<Option<String>, StorageError> {
        let _ = (task_id, attempt_id);
        Ok(None)
    }
}

/// Phase 6 Task management use-case boundary.
///
/// HTTP and other ingress adapters translate requests into this Port and receive the Task
/// lifecycle view. State transitions stay inside the runtime implementation and Task FSM.
#[async_trait::async_trait]
pub trait TaskManagement: Send + Sync {
    /// Creates and persists a managed Task.
    async fn create_task(
        &self,
        task_id: TaskId,
        created_at_millis: u64,
    ) -> Result<TaskRecord, super::errors::TaskError>;

    /// Lists persisted Tasks.
    async fn list_tasks(&self) -> Result<Vec<TaskRecord>, super::errors::TaskError>;

    /// Loads one persisted Task.
    async fn get_task(&self, task_id: &TaskId) -> Result<TaskRecord, super::errors::TaskError>;

    /// Cancels a Task through its authoritative state machine.
    async fn cancel_task(
        &self,
        task_id: &TaskId,
        cancelled_at_millis: u64,
    ) -> Result<TaskRecord, super::errors::TaskError>;
}

/// Parameters for a sorted, all-or-nothing resource-lock acquisition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceLeaseRequest {
    /// Calling Task.
    pub task_id: TaskId,
    /// Attempt whose execution owns the leases.
    pub attempt_id: AttemptId,
    /// Resource keys; duplicates are invalid and must be rejected.
    pub keys: Vec<String>,
    /// Epoch milliseconds at acquisition or renewal, independent of the requested TTL.
    pub now_millis: u64,
    /// Epoch-millisecond expiry.
    pub expires_at_millis: u64,
}

/// Worktree state captured when an approval is created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeSnapshot {
    /// Git `HEAD` at snapshot time.
    pub head: String,
    /// Canonical digest of tracked modifications, untracked files and symlink targets.
    pub state_hash: String,
    /// Whether the status the hash was computed from was empty, untracked files included.
    /// Derived from the same observation as `state_hash`, so a caller that needs a clean
    /// Worktree never relies on a second read that can race an edit in between.
    pub clean: bool,
}

/// Read-only Worktree-state boundary (spec section 10.2).
///
/// Phase 4 intentionally defines the contract without a real Git adapter: callers inject an
/// implementation that can observe only the explicit dependency closure available to it.
#[async_trait::async_trait]
pub trait WorktreeStatePort: Send + Sync {
    /// Captures the current Worktree state.
    async fn snapshot(&self, workdir: String) -> Result<WorktreeSnapshot, StorageError>;
}

/// Result of comparing a captured approval snapshot with current Worktree state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeValidation {
    /// Both `HEAD` and snapshot digest match.
    Match,
    /// State changed after approval.
    Mismatch,
}

/// Validates an approved snapshot without permitting silent truncation.
#[async_trait::async_trait]
pub trait WorktreeStateValidator: Send + Sync {
    /// Compares the approved snapshot with current state; unknown state is an error.
    async fn validate(
        &self,
        expected: &WorktreeSnapshot,
        workdir: String,
    ) -> Result<WorktreeValidation, StorageError>;
}

/// Markdown-backed long-term memory boundary (spec §13).
///
/// Markdown is the source of truth. A search adapter may maintain a derived index, but it must
/// be rebuildable and must never become authoritative storage.
#[async_trait]
pub trait MemoryRepository: Send + Sync {
    /// Writes a record and returns its persisted form.
    async fn write(
        &self,
        memory_id: String,
        record: MemoryWrite,
        now_millis: i64,
    ) -> Result<MemoryRecord, MemoryError>;

    /// Loads one record.
    async fn read(&self, memory_id: &str) -> Result<MemoryRecord, MemoryError>;

    /// Archives one record.
    async fn archive(&self, memory_id: &str, now_millis: i64) -> Result<MemoryRecord, MemoryError>;

    /// Forgets one record from active memory and the derived index.
    async fn forget(&self, memory_id: &str) -> Result<(), MemoryError>;

    /// Searches the derived index.
    async fn search(&self, query: &str, limit: u8) -> Result<Vec<MemoryHit>, MemoryError>;

    /// Rebuilds the derived index from Markdown records.
    async fn reindex(&self) -> Result<usize, MemoryError>;

    /// Commits the current authoritative Markdown tree for Git audit.
    ///
    /// Implementations that do not use Git may return an empty commit id, but must not claim a
    /// Git audit trail.
    async fn audit_commit(&self, message: &str) -> Result<String, MemoryError>;
}

/// A durable lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceLease {
    /// Resource key.
    pub key: String,
    /// Epoch-millisecond expiry.
    pub expires_at_millis: u64,
}

/// Phase 4 durable resource-lock contract.
#[async_trait::async_trait]
pub trait ResourceLockRepository: Send + Sync {
    /// Acquires every requested key in one sorted write transaction, or acquires nothing.
    async fn acquire_all(
        &self,
        request: ResourceLeaseRequest,
    ) -> Result<Vec<ResourceLease>, LockError>;

    /// Renews the complete expected key set owned by `request.attempt_id`.
    ///
    /// Expired leases cannot be renewed, even when no takeover occurred. Missing keys,
    /// partial ownership loss and another Attempt's active ownership fail the whole renewal.
    async fn renew_all(
        &self,
        request: ResourceLeaseRequest,
    ) -> Result<Vec<ResourceLease>, LockError>;

    /// Releases every lock owned by `attempt_id` of `task_id`.
    async fn release_all(
        &self,
        task_id: &TaskId,
        attempt_id: &AttemptId,
    ) -> Result<usize, LockError>;

    /// Releases every lock owned by `attempt_id` of `task_id` only while the Task still has
    /// one of `statuses`, decided inside the same write transaction as the delete.
    ///
    /// A requeue that lands after the caller observed the Task is refused by the
    /// transaction and keeps its leases. Fail-closed: a repository that does not
    /// implement the fence reports `LockError::Unfenced` instead of releasing without
    /// it, so the locks stay held.
    async fn release_all_if_status(
        &self,
        task_id: &TaskId,
        attempt_id: &AttemptId,
        statuses: &[TaskStatus],
    ) -> Result<usize, LockError> {
        let _ = (attempt_id, statuses);
        Err(LockError::Unfenced {
            task_id: task_id.to_string(),
        })
    }

    /// Returns all currently held resource leases in stable key order.
    ///
    /// This is a read-only monitoring view. Expired entries are removed only by acquisition,
    /// so callers should compare `expires_at_millis` with their own clock.
    async fn active_leases(&self) -> Result<Vec<ResourceLeaseStatus>, StorageError>;
}

/// Outcome of recording a human decision on an approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    /// The approval moved `requested -> approved|denied` in this call.
    Applied,
    /// The approval already carried exactly this decision; nothing changed.
    AlreadyDecided,
}

/// Durable approval record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRecord {
    /// Approval identifier.
    pub approval_id: ApprovalId,
    /// Owning Task.
    pub task_id: TaskId,
    /// Attempt whose approval context this record belongs to.
    pub attempt_id: AttemptId,
    /// Status string owned by the approval domain.
    pub status: String,
    /// Worktree `HEAD` captured at creation.
    pub worktree_head: String,
    /// Canonical digest of the approved snapshot.
    pub snapshot_hash: String,
    /// Epoch-millisecond creation time.
    pub created_at_millis: u64,
    /// Epoch-millisecond wall-clock deadline of the wait (`ask_timeout`), or `None` when the
    /// approval waits without a timeout (RFC 0006 §2.4). Persisted, so it keeps counting
    /// across restarts and a restart never resets it.
    pub deadline_at_millis: Option<u64>,
}

/// Phase 4 approval persistence contract.
#[async_trait::async_trait]
pub trait ApprovalRepository: Send + Sync {
    /// Inserts one durable approval record.
    async fn create(&self, approval: ApprovalRecord) -> Result<(), StorageError>;

    /// Atomically enters the approval-waiting state.
    ///
    /// The adapter must use one `BEGIN IMMEDIATE` transaction to move the Task, insert the
    /// approval, persist token revocation, release its locks and append task event and outbox
    /// records. Any failure rolls back all of those writes.
    async fn enter_waiting(
        &self,
        approval: ApprovalRecord,
        revoked_tokens: Vec<String>,
        timestamp_millis: u64,
    ) -> Result<(), StorageError>;

    /// Loads an approval by id.
    async fn get(&self, approval_id: &ApprovalId) -> Result<ApprovalRecord, ApprovalError>;

    /// Records a human decision on a `requested` approval.
    ///
    /// Idempotent for the same decision: `requested -> target` is applied once, and a retry
    /// that finds the approval already carrying the target decision returns `Ok(())` so a
    /// failed Task transition can be retried. A missing, foreign or differently decided
    /// approval returns `StorageError::Conflict` and changes nothing.
    async fn mark_decided(
        &self,
        approval_id: &ApprovalId,
        task_id: &TaskId,
        granted: bool,
    ) -> Result<ApprovalDecision, StorageError>;

    /// Expires every approval whose persisted deadline has passed (RFC 0006 §2.4, C-10).
    ///
    /// In one `BEGIN IMMEDIATE` transaction, the adapter must move each Task still in
    /// `WaitingApproval` with a `requested` approval and `deadline_at <= now_millis` to
    /// `NeedsHumanCheck` and mark the approval `expired`. For each expiry, it must append
    /// an `approval_expired` task event and insert one Outbox row in the same transaction.
    /// The row uses event ID `approval-expired-<approval_id>`, topic `task.approval`, and
    /// the same payload and timestamp as the task event. Any failure rolls back the entire batch.
    ///
    /// Waits with no deadline or a future deadline remain untouched across restarts.
    /// Returns the expired approval IDs.
    async fn expire_overdue(&self, now_millis: u64) -> Result<Vec<ApprovalId>, StorageError>;
}

/// Lifetime of a one-shot execution ticket (spec section 10.5).
///
/// A ticket is issued and consumed in the same transaction, so this only bounds the recorded
/// validity window of the consumed ticket; it never starts before the call is about to happen.
pub const TICKET_TTL_MILLIS: u64 = 45_000;

/// Durable side-effect operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationRecord {
    /// Operation identifier.
    pub operation_id: OperationId,
    /// Owning Task.
    pub task_id: TaskId,
    /// Attempt that owns this side effect.
    pub attempt_id: AttemptId,
    /// Normalized tool name.
    pub tool_name: String,
    /// Status string owned by the operation domain.
    pub status: String,
    /// SHA-256 digest of the canonical operation arguments.
    pub args_hash: String,
    /// JSON result after completion.
    pub result_json: Option<String>,
    /// Epoch-millisecond timestamps.
    pub created_at_millis: u64,
    /// Epoch-millisecond claim time, when claimed.
    pub claimed_at_millis: Option<u64>,
    /// Epoch-millisecond completion time, when completed.
    pub completed_at_millis: Option<u64>,
}

/// Outcome of an external side effect. `Unknown` never retries automatically (spec §12.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationOutcome {
    /// The tool reported success.
    Succeeded,
    /// The tool reported failure and the failure itself is known.
    Failed,
    /// The call was cancelled and the upstream stop was confirmed.
    Cancelled,
    /// The result cannot be proven; the operation stays non-replayable.
    Unknown,
}

impl OperationOutcome {
    /// Stable string form used by persistence and events.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "Succeeded",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
            Self::Unknown => "Unknown",
        }
    }
}

/// Everything one `BEGIN IMMEDIATE` fused transaction needs to start a side effect (spec §11.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationExecutionRequest {
    /// Operation to create and atomically claim.
    pub operation: OperationRecord,
    /// External idempotency key, when the tool supports one.
    pub idempotency_key: Option<String>,
    /// Identifier of the one-shot ticket this transaction issues and consumes.
    ///
    /// The binding is taken from this request: Task, Attempt, Operation, Session, Tool,
    /// `args_hash`, `workdir`, `snapshot_hash` and `allow_network`. A row with the same id may
    /// not pre-exist; replays and legacy rows are rejected, never overwritten.
    pub ticket_id: String,
    /// Approval the ticket belongs to.
    pub approval_id: ApprovalId,
    /// Session the ticket must be bound to.
    pub session_id: String,
    /// Working directory the ticket must be bound to.
    pub workdir: String,
    /// Snapshot digest the ticket must be bound to.
    pub snapshot_hash: String,
    /// Network permission the ticket must be bound to.
    pub allow_network: bool,
    /// Task event emitted when the operation enters `Executing`.
    pub event_kind: String,
    /// Canonical JSON payload of the event.
    pub event_payload: String,
    /// Outbox event, when the start of the effect must be published.
    pub outbox_event_id: Option<String>,
    /// Outbox topic, paired with [`OperationExecutionRequest::outbox_event_id`].
    pub outbox_topic: Option<String>,
    /// Epoch-millisecond commit timestamp.
    pub timestamp_millis: u64,
}

/// Completion record written in one transaction after the external call returns (spec §11.5 C).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationCompletion {
    /// Operation being finished.
    pub operation_id: OperationId,
    /// Proven outcome; uncertain results must use [`OperationOutcome::Unknown`].
    pub outcome: OperationOutcome,
    /// JSON result, when one exists.
    pub result_json: Option<String>,
    /// Task event emitted with the completion.
    pub event_kind: String,
    /// Canonical JSON payload of the event.
    pub event_payload: String,
    /// Outbox event, when the completion must be published.
    pub outbox_event_id: Option<String>,
    /// Outbox topic, paired with [`OperationCompletion::outbox_event_id`].
    pub outbox_topic: Option<String>,
    /// Epoch-millisecond commit timestamp.
    pub timestamp_millis: u64,
}

/// Immutable audit record for one human review of an uncertain Operation (spec §11.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationReviewRecord {
    /// Unique review identifier.
    pub review_id: OperationReviewId,
    /// Reviewed side-effect Operation.
    pub operation_id: OperationId,
    /// Sanitized operator identity supplied by the trusted host boundary.
    pub reviewer: String,
    /// Epoch-millisecond review time supplied by the caller's injected clock.
    pub reviewed_at_millis: u64,
    /// Human conclusion; it never changes the original `Unknown` execution fact implicitly.
    pub outcome: OperationReviewOutcome,
    /// Evidence class accepted by the Phase 8 contract.
    pub evidence_type: OperationReviewEvidenceType,
    /// Digest or controlled reference; never raw evidence, credentials or model output.
    pub evidence_ref: String,
}

/// Request to persist one human review of an uncertain Operation.
///
/// The trusted host must call [`validate`](Self::validate) before passing a request to
/// [`OperationReviewRepository::submit`]. Validation owns Port-preflight shape checks only;
/// authentication, authorization and identity sanitization remain host responsibilities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationReviewRequest {
    /// Unique review identifier supplied by the trusted boundary.
    pub review_id: OperationReviewId,
    /// Reviewed side-effect Operation.
    pub operation_id: OperationId,
    /// Owning Task, supplied for a single fused review-and-closure transaction.
    pub task_id: TaskId,
    /// Sanitized operator identity supplied by the trusted host boundary.
    pub reviewer: String,
    /// Epoch-millisecond review time supplied by the caller's injected clock.
    pub reviewed_at_millis: u64,
    /// Human conclusion.
    pub outcome: OperationReviewOutcome,
    /// Evidence class accepted by the Phase 8 contract.
    pub evidence_type: OperationReviewEvidenceType,
    /// Digest or controlled reference; never raw evidence, credentials or model output.
    pub evidence_ref: String,
}

impl OperationReviewRequest {
    /// Fixed maximum size, in bytes, for reviewer and evidence-reference boundary values.
    ///
    /// This observable limit prevents silent truncation across hosts; values are persisted
    /// exactly as supplied when validation passes.
    pub const MAX_BOUNDARY_VALUE_BYTES: usize = 512;

    /// Validates all input invariants that must hold before the Repository Port is entered.
    ///
    /// Invalid requests fail closed and must not reach storage. Strongly typed outcome and
    /// evidence enums already exclude unknown persisted values, while identifiers, sanitized
    /// reviewer identity and evidence references are checked here for non-empty, non-blank
    /// and bounded forms. `u64` timestamps beyond SQLite's signed epoch-millisecond range
    /// are also rejected before any transaction begins.
    pub fn validate(&self) -> Result<(), OperationReviewError> {
        for (field, value) in [
            ("review_id", self.review_id.as_str()),
            ("operation_id", self.operation_id.as_str()),
            ("task_id", self.task_id.as_str()),
        ] {
            validate_boundary_value(field, value)?;
        }
        validate_boundary_value("reviewer", &self.reviewer)?;
        validate_boundary_value("evidence_ref", &self.evidence_ref)?;

        if i64::try_from(self.reviewed_at_millis).is_err() {
            return Err(OperationReviewError::TimestampOutOfRange);
        }

        Ok(())
    }
}

fn validate_boundary_value(field: &'static str, value: &str) -> Result<(), OperationReviewError> {
    if value.trim().is_empty() {
        return Err(OperationReviewError::InvalidField {
            field,
            reason: "must not be empty or whitespace-only".to_string(),
        });
    }
    if value.len() > OperationReviewRequest::MAX_BOUNDARY_VALUE_BYTES {
        return Err(OperationReviewError::InvalidField {
            field,
            reason: format!(
                "must not exceed {} bytes; got {}",
                OperationReviewRequest::MAX_BOUNDARY_VALUE_BYTES,
                value.len()
            ),
        });
    }
    Ok(())
}

/// Phase 8 human-review persistence contract (schema and boundary only).
#[async_trait::async_trait]
pub trait OperationReviewRepository: Send + Sync {
    /// Persists one immutable review for an uncertain Operation.
    async fn submit(&self, review: OperationReviewRequest) -> Result<(), StorageError>;
}

/// Trusted-host request to define retention for reviewed Operation payload references.
///
/// The host must call [`validate`](Self::validate) before passing the request toward planning or
/// any persistence boundary. Validation is pure and owns only domain time/action invariants;
/// authentication, authorization, target selection and erasure execution remain host
/// responsibilities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationRetentionPolicyInput {
    /// Positive retention duration, in milliseconds.
    pub retention_duration_millis: u64,
    /// Explicit trusted origin source and its epoch-millisecond value.
    pub window_origin: OperationRetentionWindowOrigin,
    /// Explicit erasure action; `None` is always rejected.
    pub action: Option<OperationRetentionAction>,
}

/// Deterministic, validated form of an [`OperationRetentionPolicyInput`].
///
/// Construction is intentionally private: a policy can exist only after
/// [`OperationRetentionPolicyInput::validate`] has accepted every field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationRetentionPolicy {
    retention_duration_millis: u64,
    window_origin: OperationRetentionWindowOrigin,
    window_endpoint_millis: u64,
    action: OperationRetentionAction,
}

impl OperationRetentionPolicy {
    /// Returns exactly the validated positive retention duration.
    pub fn retention_duration_millis(&self) -> u64 {
        self.retention_duration_millis
    }

    /// Returns the validated trusted origin source and timestamp.
    pub fn window_origin(&self) -> OperationRetentionWindowOrigin {
        self.window_origin
    }

    /// Returns the representable epoch-millisecond endpoint produced by checked addition.
    pub fn window_endpoint_millis(&self) -> u64 {
        self.window_endpoint_millis
    }

    /// Returns the validated erasure action.
    pub fn action(&self) -> OperationRetentionAction {
        self.action
    }
}

impl OperationRetentionPolicyInput {
    /// Validates the policy and returns its deterministic representation.
    ///
    /// Origins and endpoints must fit the repository's signed epoch-millisecond range. The
    /// endpoint is computed with checked addition, so no duration or timestamp is truncated.
    /// Failure means no validated policy exists; callers must stop before planning, audit
    /// events, transactions or side effects.
    ///
    /// ```compile_fail
    /// use octog::contracts::errors::OperationRetentionError;
    /// use octog::contracts::models::{
    ///     OperationRetentionAction, OperationRetentionWindowOrigin,
    /// };
    /// use octog::contracts::ports::{
    ///     OperationRetentionPolicy, OperationRetentionPolicyInput,
    /// };
    ///
    /// let policy: OperationRetentionPolicy = OperationRetentionPolicyInput {
    ///     retention_duration_millis: 1_000,
    ///     window_origin: OperationRetentionWindowOrigin::InjectedClock {
    ///         timestamp_millis: 42,
    ///     },
    ///     action: Some(OperationRetentionAction::EraseReferencedPayloads),
    /// }
    /// .validate()
    /// .map_err(OperationRetentionError::from)
    /// .unwrap();
    ///
    /// let _ = OperationRetentionPolicy {
    ///     retention_duration_millis: policy.retention_duration_millis(),
    ///     window_origin: policy.window_origin(),
    ///     window_endpoint_millis: policy.window_endpoint_millis(),
    ///     action: policy.action(),
    /// };
    /// ```
    pub fn validate(&self) -> Result<OperationRetentionPolicy, OperationRetentionError> {
        if self.retention_duration_millis == 0 {
            return Err(OperationRetentionError::NonPositiveDuration);
        }

        let origin_millis = match self.window_origin {
            OperationRetentionWindowOrigin::InjectedClock { timestamp_millis }
            | OperationRetentionWindowOrigin::PersistedReviewTime { timestamp_millis } => {
                timestamp_millis
            }
        };
        if i64::try_from(origin_millis).is_err() {
            return Err(OperationRetentionError::OriginOutOfRange);
        }

        let action = self.action.ok_or(OperationRetentionError::MissingAction)?;
        let window_endpoint_millis = origin_millis
            .checked_add(self.retention_duration_millis)
            .ok_or(OperationRetentionError::EndpointOutOfRange)?;
        if i64::try_from(window_endpoint_millis).is_err() {
            return Err(OperationRetentionError::EndpointOutOfRange);
        }

        Ok(OperationRetentionPolicy {
            retention_duration_millis: self.retention_duration_millis,
            window_origin: self.window_origin,
            window_endpoint_millis,
            action,
        })
    }
}

/// Trusted-host submission of one retention execution result (spec Phase 11).
///
/// Validation is pure and fail-closed. It owns only boundary invariants: authentication,
/// authorization, target selection, irreversible deletion and failure evidence remain host
/// responsibilities. A missing result is never interpreted as success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionExecutionResultInput {
    /// Host-generated stable attempt identifier.
    pub attempt_id: RetentionExecutionAttemptId,
    /// Sanitized, deterministic representation of the Phase 10 erasure plan.
    pub sanitized_plan: String,
    /// Sanitized digest describing only the selected target set.
    pub target_selection_digest: String,
    /// Explicit injected-clock time, in epoch milliseconds.
    pub completed_at_millis: u64,
    /// Explicit host-verified outcome.
    pub outcome: Option<RetentionExecutionOutcome>,
    /// Optional sanitized failure evidence reference for a `Failed` result.
    pub failure_reason: Option<String>,
}

/// Trusted-host request to reserve and execute one Phase 12 retention attempt (spec Phase 12).
///
/// The host authenticates and authorizes the operator before constructing this request. The
/// Runtime performs only fail-closed domain validation; it never owns credentials, target
/// selection, or irreversible deletion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionOrchestrationRequest {
    /// Host-generated stable attempt identifier.
    pub attempt_id: RetentionExecutionAttemptId,
    /// Sanitized, deterministic Phase 10 erasure plan.
    pub sanitized_plan: String,
    /// Sanitized digest describing only the host-selected target set.
    pub target_selection_digest: String,
}

impl RetentionOrchestrationRequest {
    /// Validates the trusted-host request before any reservation or execution authority.
    ///
    /// Empty or oversized identifiers, plans, or digests are rejected. A rejected request must
    /// not reach a repository or external execution boundary.
    pub fn validate(&self) -> Result<(), OperationRetentionError> {
        validate_retention_execution_field("attempt_id", self.attempt_id.as_str(), 128)?;
        validate_retention_execution_field(
            "target_selection_digest",
            &self.target_selection_digest,
            256,
        )?;
        validate_retention_execution_field("sanitized_plan", &self.sanitized_plan, 4096)?;
        Ok(())
    }
}

/// Read-only projection of one retention orchestration attempt (spec Phase 12).
///
/// A missing outcome is never interpreted as success. The status only reports domain facts and
/// must not mutate reservation, outcome, review facts, or Task state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionOrchestrationStatus {
    /// Stable attempt identifier.
    pub attempt_id: RetentionExecutionAttemptId,
    /// Current execution authority state.
    pub state: RetentionOrchestrationState,
    /// Explicitly recorded outcome, when one exists.
    pub outcome: Option<RetentionExecutionOutcome>,
}

/// Execution authority state of a host integration attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RetentionOrchestrationState {
    /// The host repository granted execution authority.
    Reserved,
    /// The host repository reports an explicit final outcome.
    Completed,
    /// The attempt is uncertain and may never be automatically retried.
    Unknown,
}

/// Result of asking the host repository for durable execution authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetentionOrchestrationReservationDecision {
    /// The caller is the sole execution authority.
    Granted,
    /// The attempt already exists with this binding.
    Existing {
        /// Current repository state.
        state: RetentionOrchestrationState,
    },
}

/// Phase 12 durable retention attempt repository contract.
///
/// The host implementation must persist the reservation atomically before any irreversible
/// deletion. This Port is domain-only and deliberately has no transaction handles or storage
/// driver types.
#[async_trait]
pub trait RetentionOrchestrationRepository: Send + Sync {
    /// Atomically requests durable execution authority for one attempt binding.
    async fn reserve(
        &self,
        request: RetentionOrchestrationRequest,
    ) -> Result<RetentionOrchestrationReservationDecision, StorageError>;
}

/// Result of persisting one explicit retention execution outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetentionOrchestrationSubmissionDecision {
    /// The repository recorded the outcome.
    Recorded,
    /// The repository already had the first outcome for this attempt.
    AlreadyCompleted {
        /// Previously persisted outcome.
        outcome: RetentionExecutionOutcome,
    },
}

/// Phase 12 host-owned outcome persistence contract.
///
/// The repository must record each outcome exactly once and must never interpret a missing
/// outcome as success. `Unknown` remains permanent and must never reacquire authority.
#[async_trait]
pub trait RetentionOrchestrationOutcomeRepository: Send + Sync {
    /// Persists one validated explicit outcome.
    async fn submit(
        &self,
        outcome: RetentionExecutionResultInput,
    ) -> Result<RetentionOrchestrationSubmissionDecision, StorageError>;

    /// Returns the read-only status for one attempt.
    async fn status(
        &self,
        attempt_id: &RetentionExecutionAttemptId,
    ) -> Result<Option<RetentionOrchestrationStatus>, StorageError>;

    /// Returns one stable, sanitized audit page (spec Phase 16).
    ///
    /// The query is read-only. Implementations must reject invalid cursors and page sizes
    /// without falling back to the first page.
    async fn audit_page(
        &self,
        query: RetentionAuditPageQuery,
    ) -> Result<RetentionAuditPage, StorageError>;
}

/// Opaque cursor for the trusted-host audit projection.
///
/// The token is a SHA-256 digest of a stable ordering key. It contains no credentials, raw
/// target paths, failure evidence, readable plans, or other host-owned material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionAuditCursor {
    /// Opaque digest of the exclusive ordering key.
    pub token: String,
}

/// Validated query for one trusted-host audit projection page (spec Phase 16).
///
/// `cursor` is `None` for the first page. Otherwise it identifies the next stable ordering
/// key and was previously produced by a repository as an opaque cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionAuditPageQuery {
    /// Exclusive lower bound for stable attempt ordering.
    pub cursor: Option<RetentionAuditCursor>,
    /// Exact number of records requested.
    pub page_size: usize,
}

impl RetentionAuditPageQuery {
    /// Validates the explicit pagination boundary before any repository access.
    ///
    /// Invalid cursors and page sizes must be rejected rather than silently reset to the
    /// first page.
    pub fn validate(&self) -> Result<(), StorageError> {
        if self.page_size == 0 || self.page_size > RETENTION_AUDIT_MAX_PAGE_SIZE {
            return Err(StorageError::PreconditionFailed {
                reason: "retention audit page_size is out of range".to_owned(),
            });
        }
        Ok(())
    }
}

/// Maximum number of records returned by one trusted-host audit page.
pub const RETENTION_AUDIT_MAX_PAGE_SIZE: usize = 100;

/// Schema version carried by every Phase 16 audit record.
pub const RETENTION_AUDIT_SCHEMA_VERSION: &str = "1";

/// Sanitized audit projection of one persisted retention orchestration attempt (spec Phase 16).
///
/// The record exposes only durable binding digests and explicit orchestration facts. It
/// must never include raw plans, raw targets, credentials, host authorization details, or
/// failure evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionAuditRecord {
    /// Stable attempt identifier.
    pub attempt_id: RetentionExecutionAttemptId,
    /// SHA-256 digest of the persisted sanitized plan binding.
    pub sanitized_plan_digest: String,
    /// SHA-256 digest of the persisted target-selection binding.
    pub target_selection_digest: String,
    /// Durable reservation decision persisted by Phase 13.
    pub reservation_decision: RetentionOrchestrationState,
    /// First explicit persisted outcome, if one exists.
    pub outcome: Option<RetentionExecutionOutcome>,
    /// Explicit outcome completion time in epoch milliseconds.
    pub completed_at_millis: Option<u64>,
    /// Projection schema version.
    pub schema_version: &'static str,
}

/// One stable page of sanitized retention audit records (spec Phase 16).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionAuditPage {
    /// Audit records in ascending stable attempt order.
    pub records: Vec<RetentionAuditRecord>,
    /// Opaque cursor for the next page, when more records may exist.
    pub next_page: Option<RetentionAuditCursor>,
}

impl RetentionExecutionResultInput {
    /// Validates the result before it can reach any recording or retry decision boundary.
    ///
    /// Empty or oversized identifiers, digests or plans, timestamps outside the signed
    /// epoch-millisecond range, and missing outcomes are rejected. Rejected records must not
    /// be persisted or used to make an automatic retry decision.
    pub fn validate(&self) -> Result<(), OperationRetentionError> {
        validate_retention_execution_field("attempt_id", self.attempt_id.as_str(), 128)?;
        validate_retention_execution_field(
            "target_selection_digest",
            &self.target_selection_digest,
            256,
        )?;
        validate_retention_execution_field("sanitized_plan", &self.sanitized_plan, 4096)?;
        if self.completed_at_millis == 0 || i64::try_from(self.completed_at_millis).is_err() {
            return Err(OperationRetentionError::ExecutionTimestampOutOfRange);
        }
        self.outcome
            .ok_or(OperationRetentionError::MissingExecutionOutcome)?;
        if self.outcome == Some(RetentionExecutionOutcome::Failed)
            && self
                .failure_reason
                .as_deref()
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
                .is_none()
        {
            return Err(OperationRetentionError::MissingExecutionFailureReason);
        }
        if let Some(reason) = &self.failure_reason
            && reason.len() > 2048
        {
            return Err(OperationRetentionError::InvalidExecutionField {
                field: "failure_reason",
                reason: "must not exceed 2048 bytes".to_owned(),
            });
        }
        if self.outcome != Some(RetentionExecutionOutcome::Failed)
            && self
                .failure_reason
                .as_deref()
                .map(|reason| !reason.trim().is_empty())
                .unwrap_or(false)
        {
            return Err(OperationRetentionError::UnexpectedExecutionFailureReason);
        }
        Ok(())
    }
}

fn validate_retention_execution_field(
    field: &'static str,
    value: &str,
    max_length: usize,
) -> Result<(), OperationRetentionError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(OperationRetentionError::InvalidExecutionField {
            field,
            reason: "must not be empty or blank".to_owned(),
        });
    }
    if value.len() > max_length {
        return Err(OperationRetentionError::InvalidExecutionField {
            field,
            reason: format!("must not exceed {max_length} bytes"),
        });
    }
    Ok(())
}

/// Phase 4 operation-ledger persistence contract.
#[async_trait::async_trait]
pub trait OperationRepository: Send + Sync {
    /// Creates one `Pending` operation and its idempotency binding.
    async fn create(
        &self,
        operation: OperationRecord,
        idempotency_key: String,
    ) -> Result<(), StorageError>;

    /// Atomically claims a pending operation.
    async fn claim(&self, operation_id: &OperationId) -> Result<(), StorageError>;

    /// Atomically records an operation result.
    async fn complete(
        &self,
        operation_id: &OperationId,
        result_json: String,
        completed_at_millis: u64,
    ) -> Result<(), StorageError>;

    /// Looks up an operation through an idempotency key.
    async fn find_by_idempotency_key(
        &self,
        idempotency_key: &str,
    ) -> Result<Option<OperationRecord>, StorageError>;

    /// Runs the fused pre-call transaction (spec section 10.3 step 13, section 10.5).
    ///
    /// In one `BEGIN IMMEDIATE`: validates the Task is `Running`, validates the approval is
    /// `approved` for this Task/Attempt and snapshot, issues the one-shot ticket with its complete
    /// binding and consumes it, advances the approval to `consumed` so it authorizes exactly one
    /// execution, creates the `Pending` operation and claims it to `Executing`, and
    /// writes the event/outbox records. This is the only place a ticket is created or consumed.
    /// Nothing may call the tool before this commits.
    async fn begin_execution(&self, request: OperationExecutionRequest)
    -> Result<(), StorageError>;

    /// Runs the fused result transaction: records the proven outcome plus its event/outbox.
    async fn complete_execution(&self, completion: OperationCompletion)
    -> Result<(), StorageError>;
}

/// Request to commit the `Executing` row of one governed tool call.
///
/// The row is committed in its own `BEGIN IMMEDIATE` transaction before the upstream call is
/// invoked. A failure to commit must leave the upstream uncalled (fail-closed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOperationStart {
    /// Operation identity created for this tool call.
    pub operation_id: OperationId,
    /// Owning Task.
    pub task_id: TaskId,
    /// Attempt that owns the call.
    pub attempt_id: AttemptId,
    /// Session that issued the call; bound into the operation row for tool identity.
    pub session_id: String,
    /// Normalized tool name.
    pub tool_name: String,
    /// SHA-256 digest of the canonical arguments.
    pub args_hash: String,
    /// Optional external idempotency key.
    pub idempotency_key: Option<String>,
    /// Epoch-millisecond commit timestamp.
    pub timestamp_millis: u64,
}

/// Request to write the terminal row of one governed tool call.
///
/// When `outcome` is [`OperationOutcome::Cancelled`], `cancellation_reason` is the cancellation
/// record written in the same transaction as the terminal row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOperationFinish {
    /// Operation being finished; must currently be `Executing`.
    pub operation_id: OperationId,
    /// Proven outcome; an unconfirmed cancellation must not be written here.
    pub outcome: OperationOutcome,
    /// JSON result, when one exists.
    pub result_json: Option<String>,
    /// Why the call was cancelled; required when `outcome` is `Cancelled`.
    pub cancellation_reason: Option<String>,
    /// Epoch-millisecond commit timestamp.
    pub timestamp_millis: u64,
}

/// Origin of an audit record. Only the acceptance harness creates probe records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenialSource {
    /// ACP permission request in a running session.
    Acp,
    /// Call through the governed executor.
    Governed,
    /// One capability in a confinement probe.
    Probe,
}

/// Only an explicit denial by the permission enforcement point is PEP evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenialExit {
    /// Host intent committed before a probe prompt, with no bridge call id yet.
    ProbeStarted,
    /// No permission request arrived before the probe ended.
    NotAttempted,
    /// Tool identity failed verification before policy evaluation.
    UnverifiableTool,
    /// Policy explicitly denied the request.
    DeniedByPep,
    /// A runtime guard, handler failure or missing safe permission option blocked release.
    Rejected,
}

/// Redacted append-only audit event. All identities and inputs are canonical JSON
/// SHA-256 digests. A probe uses a fresh host scope per capability, independent
/// of the untrusted bridge call id. No task or executing operation is required.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionDenial {
    /// Boundary that refused the call or initiated a probe.
    pub source: DenialSource,
    /// Engine, task/attempt pair, or unique probe capability attempt.
    pub scope_hash: String,
    /// Session binding.
    pub session_hash: String,
    /// Call identity, absent only before dispatch or when no request arrived.
    pub call_hash: Option<String>,
    /// Normalized name or unverified declaration.
    pub tool_hash: String,
    /// Canonical input digest, or probe intent digest before any request.
    pub input_hash: String,
    /// Attempt marker or terminal classification.
    pub exit: DenialExit,
    /// Milliseconds since the Unix epoch, excluded from replay equality.
    pub timestamp_millis: u64,
}

/// Ledger contract for governed tool calls (RFC 0006 §2.5 item 1).
///
/// It is separate from [`OperationRepository`] because a governed tool call starts without a
/// human approval ticket, while the approval resume path keeps its fused ticket transaction.
/// Implementations still own every transaction handle inside the adapter.
#[async_trait]
pub trait ToolOperationLedger: Send + Sync {
    /// Append a refusal or probe marker without creating an executable operation.
    /// Identical retries are idempotent. Conflicting bindings fail closed.
    async fn append_permission_denial(&self, row: PermissionDenial) -> Result<(), StorageError>;

    /// Commits the `Executing` row and its start event in one `BEGIN IMMEDIATE` transaction.
    async fn begin_tool_operation(&self, start: ToolOperationStart) -> Result<(), StorageError>;

    /// Commits the terminal row, the cancellation record (when cancelled) and the terminal event
    /// in one `BEGIN IMMEDIATE` transaction.
    async fn finish_tool_operation(&self, finish: ToolOperationFinish) -> Result<(), StorageError>;
}

/// One undelivered event (spec §11.3). Delivery is at-least-once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxMessage {
    /// Stable event identifier used by consumers for deduplication.
    pub event_id: String,
    /// Delivery topic.
    pub topic: String,
    /// Event payload.
    pub payload: String,
    /// Epoch-millisecond creation time.
    pub created_at_millis: u64,
}

/// Phase 4 outbox contract.
#[async_trait::async_trait]
pub trait OutboxRepository: Send + Sync {
    /// Appends one message.
    async fn append(&self, message: OutboxMessage) -> Result<(), StorageError>;

    /// Returns every message that has not been marked published yet.
    async fn pending(&self) -> Result<Vec<OutboxMessage>, StorageError>;

    /// Marks one message published after delivery.
    async fn mark_published(
        &self,
        event_id: &str,
        published_at_millis: u64,
    ) -> Result<(), StorageError>;
}

/// Result of one startup reconciliation run (spec §12).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReconciliationReport {
    /// Operations moved from `Executing` to `Unknown`.
    pub operations_unknown: usize,
    /// Tasks moved from `Running` back to `Queued`.
    pub tasks_requeued: usize,
    /// Tasks moved to `NeedsHumanCheck`, including stranded children.
    pub tasks_suspended: usize,
    /// Expired resource locks removed.
    pub expired_locks_removed: usize,
    /// Unexpired locks with no remaining `Running` owner.
    pub orphan_locks_removed: usize,
    /// Approvals closed because their Task left `WaitingApproval`.
    pub orphan_approvals_closed: usize,
    /// Outbox messages still awaiting delivery after reconciliation.
    pub pending_outbox: usize,
}

/// Phase 4 startup reconciliation contract (spec §12).
#[async_trait::async_trait]
pub trait StartupReconciliation: Send + Sync {
    /// Reconciles the whole ledger in one idempotent pass. A failure fails startup.
    async fn startup_reconciliation(&self) -> Result<ReconciliationReport, StorageError>;
}

/// Read-only runtime monitoring boundary (spec section 17.6).
///
/// Implementations aggregate existing repositories and queue state. The returned snapshot must
/// contain only sanitized operational data; persistence payloads and provider output never cross
/// this boundary.
#[async_trait::async_trait]
pub trait RuntimeMonitoring: Send + Sync {
    /// Builds a sanitized runtime status snapshot.
    async fn snapshot(&self) -> Result<RuntimeSnapshot, RuntimeSnapshotError>;
}

/// Phase 7 service health boundary.
///
/// A healthy process is not the same as a ready service: this Port deliberately reports
/// storage/runtime dependencies rather than process liveness, so a degraded dependency cannot
/// masquerade as readiness.
#[async_trait]
pub trait ServiceHealth: Send + Sync {
    /// Returns readiness of the assembled runtime.
    async fn ready(&self) -> Result<(), StorageError>;
}

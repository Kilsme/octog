// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Layered error model (spec §4.5).
//!
//! The core contracts expose only these domain errors. Adapters map lower-level failures
//! into them and keep the context that matters, so `sqlx::Error`, `reqwest::Error`, RMCP
//! and ACP SDK types are **not allowed** here. Error messages are for logs and operations;
//! they must never contain credentials, full prompts or model output.

use thiserror::Error;

/// Failure while interacting with an Agent Session or an Engine.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum AgentError {
    /// The Engine is currently unavailable (not started, crashed, or failed a health check).
    #[error("engine unavailable: {reason}")]
    EngineUnavailable {
        /// Why it failed.
        reason: String,
    },
    /// The Session is closed and accepts no further prompts.
    #[error("session {session_id} is closed")]
    SessionClosed {
        /// The closed Session.
        session_id: String,
    },
    /// A turn is already running on this Session.
    ///
    /// One Session is one conversation. Two turns on it would interleave on the transcript, and
    /// the rollback a failed turn performs would delete the other turn's messages, so the second
    /// request is refused rather than queued.
    #[error("session {session_id} already has a turn in progress")]
    SessionBusy {
        /// The busy Session.
        session_id: String,
    },
    /// The operation was aborted because it was cancelled.
    #[error("operation cancelled")]
    Cancelled,
    /// The Engine returned data that violates the protocol.
    #[error("protocol violation: {reason}")]
    Protocol {
        /// Details of the violation.
        reason: String,
    },
    /// The operation timed out.
    #[error("timed out after {millis} ms")]
    Timeout {
        /// Timeout threshold in milliseconds.
        millis: u64,
    },
    /// The tool-calling loop hit its step limit without reaching an answer.
    ///
    /// This is a failure, not a partial success: a model that keeps calling tools after the
    /// budget is exhausted has not answered, and returning its last intermediate text would pass
    /// an unfinished result off as a finished one.
    #[error("tool loop exceeded {steps} steps without an answer")]
    ToolLoopExceeded {
        /// The limit that was reached.
        steps: u32,
    },
    /// A permission decision denied the call or failed.
    #[error("permission error: {0}")]
    Permission(#[from] PermissionError),
    /// Routing, registration or Engine lifecycle failure (spec §2.2).
    ///
    /// Kept as a domain variant so callers can tell "no Engine is registered" from "the Engine
    /// refused this prompt" without matching on message text.
    #[error("engine error: {0}")]
    Engine(#[from] EngineError),
}

/// Engine lifecycle and capability errors.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum EngineError {
    /// A required session control failed. No bridge diagnostics cross the admission boundary.
    #[error("session admission failed: {}", .0.as_str())]
    Admission(super::harness::ReadinessReason),
    /// No Engine is registered under this id.
    #[error("engine {engine} is not registered")]
    NotFound {
        /// Engine identifier.
        engine: String,
    },
    /// Two Engines were registered under the same id.
    #[error("engine {engine} is already registered")]
    DuplicateId {
        /// Engine identifier.
        engine: String,
    },
    /// An Engine id does not follow `<kind>:<name>` with a known kind.
    #[error("engine id {engine} is not of the form <acp|llm>:<name>")]
    InvalidId {
        /// The rejected identifier.
        engine: String,
    },
    /// The Engine failed to start (missing executable, handshake failure, ...).
    #[error("engine {engine} failed to start: {reason}")]
    StartupFailed {
        /// Engine identifier.
        engine: String,
        /// Why it failed.
        reason: String,
    },
    /// The health check did not pass.
    #[error("engine {engine} is unhealthy: {reason}")]
    Unhealthy {
        /// Engine identifier.
        engine: String,
        /// Why it failed.
        reason: String,
    },
    /// The Engine does not support the requested capability.
    #[error("engine {engine} does not support {capability}")]
    UnsupportedCapability {
        /// Engine identifier.
        engine: String,
        /// Capability name, for example `dynamic_effort`.
        capability: String,
    },
}

/// Errors raised while deciding permissions.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum PermissionError {
    /// Denied by policy.
    #[error("tool {tool} denied: {reason}")]
    Denied {
        /// Normalized tool name.
        tool: String,
        /// Why it was denied.
        reason: String,
    },
    /// The tool name failed normalization and must be treated as a hard denial.
    #[error("invalid tool name {name}: {reason}")]
    InvalidToolName {
        /// The original name, or the name that failed to normalize.
        name: String,
        /// Why it failed.
        reason: String,
    },
    /// The permission handler itself is unavailable.
    #[error("permission handler unavailable: {reason}")]
    HandlerUnavailable {
        /// Why it failed.
        reason: String,
    },
}

/// Failure while executing a tool call on behalf of an Engine.
///
/// Kept separate from [`AgentError`] because a tool failure is normally **fed back to the model**
/// as a tool result, not returned to the caller: the model has to see "that did not work" and
/// decide what to do next. Only an executor that cannot run at all aborts the turn.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ToolError {
    /// The call was denied by policy.
    #[error("tool {tool} denied: {reason}")]
    Denied {
        /// Normalized tool name.
        tool: String,
        /// Why it was denied.
        reason: String,
    },
    /// The call was executed and failed.
    #[error("tool {tool} failed: {reason}")]
    Failed {
        /// Normalized tool name.
        tool: String,
        /// Why it failed.
        reason: String,
    },
    /// The arguments did not match what the tool expects.
    #[error("tool {tool} received invalid arguments: {reason}")]
    InvalidArguments {
        /// Normalized tool name.
        tool: String,
        /// Why the arguments were rejected.
        reason: String,
    },
    /// No executor is available to run calls at all.
    #[error("no tool executor is available")]
    Unavailable,
    /// A side-effect call was refused because its ledger binding could not be proven.
    #[error("tool {tool} denied: durable operation binding is unavailable")]
    LedgerBindingUnavailable {
        /// Normalized tool name.
        tool: String,
    },
    /// The call was cancelled and the upstream stop was confirmed.
    #[error("tool {tool} cancelled: {reason}")]
    Cancelled {
        /// Normalized tool name.
        tool: String,
        /// Why the call was aborted.
        reason: String,
    },
    /// The call was cancelled but the upstream stop could not be confirmed within the evidence
    /// window; the ledger row must stay `Executing` for restart reconciliation.
    #[error("tool {tool} cancellation unconfirmed: upstream stop was not proven")]
    CancellationUnconfirmed {
        /// Normalized tool name.
        tool: String,
    },
}

/// Task state machine and lifecycle errors.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum TaskError {
    /// An illegal state transition.
    ///
    /// Terminal statuses having no outgoing edges and a suspended status not being allowed
    /// to resume straight into `Running` are expressed by this same variant: `from`/`to`
    /// already pinpoint the problem, so no extra variant is needed.
    #[error("illegal transition: {from} -> {to}")]
    IllegalTransition {
        /// Current status.
        from: &'static str,
        /// Status the caller wanted to enter.
        to: &'static str,
    },

    /// A Task input violates a management API invariant.
    #[error("invalid task request: {reason}")]
    InvalidRequest {
        /// Why the request was rejected.
        reason: String,
    },

    /// Persistence rejected or could not complete the request.
    #[error(transparent)]
    Storage(#[from] StorageError),
}

/// Persistence-layer errors.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum StorageError {
    /// The database is unavailable.
    #[error("storage unavailable: {reason}")]
    Unavailable {
        /// Why it failed.
        reason: String,
    },
    /// Concurrent write conflict.
    #[error("write conflict on {resource}")]
    Conflict {
        /// The contested resource.
        resource: String,
    },
    /// The record does not exist.
    #[error("{entity} {id} not found")]
    NotFound {
        /// Entity name.
        entity: String,
        /// Entity identifier.
        id: String,
    },
    /// Data is corrupt or violates a constraint.
    #[error("storage corruption: {reason}")]
    Corrupt {
        /// Why it failed.
        reason: String,
    },
    /// A pre-call precondition failed (Task state, ticket binding or idempotency binding).
    #[error("operation precondition failed: {reason}")]
    PreconditionFailed {
        /// Why the fused transaction refused to start the side effect.
        reason: String,
    },
    /// Startup configuration was rejected during composition preflight. Typed so the binary can
    /// report it as the configuration exit code (RFC 0269 §4a) without matching on text.
    #[error("invalid runtime configuration: {reason}")]
    InvalidConfiguration {
        /// Non-sensitive reason; never an absolute path.
        reason: String,
    },
    /// A retention attempt reservation is already bound to different execution inputs.
    #[error("retention attempt reservation is already bound to different execution inputs")]
    RetentionBindingConflict,
    /// An Operation review violated the append-only, state-matching review contract.
    #[error("operation review rejected: {reason}")]
    OperationReviewRejected {
        /// Why the review request was not accepted.
        reason: String,
    },
}

/// Operation Review request validation errors.
///
/// These failures are owned by the trusted host boundary and must be handled before calling
/// [`crate::contracts::ports::OperationReviewRepository::submit`], so they never enter the
/// review transaction.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum OperationReviewError {
    /// A request field is empty, blank or longer than its fixed boundary.
    #[error("invalid operation review request {field}: {reason}")]
    InvalidField {
        /// Validated field name.
        field: &'static str,
        /// Why the field was rejected.
        reason: String,
    },
    /// The timestamp cannot be represented as an epoch millisecond value.
    #[error("reviewed_at_millis is not representable as epoch milliseconds")]
    TimestampOutOfRange,
}

/// Operation Review retention-policy validation errors.
///
/// These failures are pre-Port domain failures. They must not enter planning, persistence,
/// events or any external side effect.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum OperationRetentionError {
    /// The retention duration is zero.
    #[error("retention_duration_millis must be positive")]
    NonPositiveDuration,
    /// The window origin cannot be represented as an epoch millisecond value.
    #[error("retention window origin is not representable as epoch milliseconds")]
    OriginOutOfRange,
    /// Checked endpoint addition overflowed or left the epoch-millisecond range.
    #[error("retention window endpoint is not representable as epoch milliseconds")]
    EndpointOutOfRange,
    /// No explicit erasure action was supplied.
    #[error("retention action must be explicit")]
    MissingAction,
    /// An execution request field is empty, blank or longer than its fixed boundary.
    #[error("invalid retention execution request {field}: {reason}")]
    InvalidExecutionField {
        /// Validated field name.
        field: &'static str,
        /// Why the field was rejected.
        reason: String,
    },
    /// The execution timestamp cannot be represented as an epoch millisecond value.
    #[error("execution timestamp is not representable as epoch milliseconds")]
    ExecutionTimestampOutOfRange,
    /// No explicit execution outcome was supplied.
    #[error("retention execution outcome must be explicit")]
    MissingExecutionOutcome,
    /// A `Failed` execution result did not include sanitized failure evidence.
    #[error("failed retention execution must include failure reason")]
    MissingExecutionFailureReason,
    /// A non-failed result unexpectedly included failure evidence.
    #[error("retention execution failure reason requires Failed outcome")]
    UnexpectedExecutionFailureReason,
    /// The in-memory execution registry lock was poisoned.
    #[error("retention execution registry state is unavailable")]
    ExecutionRegistryPoisoned,
    /// The trusted-host orchestration plan is missing.
    #[error("retention orchestration sanitized_plan is required")]
    MissingOrchestrationPlan,
    /// The orchestration attempt identifier is required.
    #[error("retention orchestration attempt_id is required")]
    MissingOrchestrationAttempt,
}

/// Resource lock errors.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum LockError {
    /// Expiry is not in the future or cannot be represented in storage.
    #[error("invalid resource lease time")]
    InvalidLeaseTime,
    /// The caller cancelled the acquisition; no lock is retained.
    #[error("lock acquisition for task {task_id} was cancelled")]
    Cancelled {
        /// Calling Task.
        task_id: String,
    },
    /// The resource is held by another Task.
    #[error("resource {key} is held by task {owner}")]
    Conflict {
        /// Resource key.
        key: String,
        /// Current holder.
        owner: String,
    },
    /// The lock was not acquired within the budget.
    #[error("timed out acquiring {count} resource(s) after {millis} ms")]
    Timeout {
        /// Number of requested resources.
        count: usize,
        /// Wait threshold in milliseconds.
        millis: u64,
    },
    /// Release or renewal found that the caller is not the holder.
    #[error("task {task_id} does not own resource {key}")]
    NotOwner {
        /// The calling Task.
        task_id: String,
        /// Resource key.
        key: String,
    },
    /// Renewal found an expired lease before any takeover; the Attempt must stop and a later
    /// eligible execution may acquire the resource again.
    #[error("resource {key} lease for task {task_id} has expired")]
    LeaseExpired {
        /// The calling Task.
        task_id: String,
        /// Resource key.
        key: String,
    },
    /// Acquisition or renewal requires an active Attempt owned by the calling Task.
    #[error("task {task_id} has no active attempt {attempt_id}")]
    AttemptNotActive {
        /// The calling Task.
        task_id: String,
        /// Attempt that must exist, belong to the Task and not have ended.
        attempt_id: String,
    },
    /// The repository cannot fence a release on the Task status. Fail-closed: the
    /// locks stay held rather than being released without the fence.
    #[error("resource lock repository cannot fence the release for task {task_id}")]
    Unfenced {
        /// Calling Task.
        task_id: String,
    },
}

/// Approval and ticket errors.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ApprovalError {
    /// The approval record does not exist.
    #[error("approval {approval_id} not found")]
    NotFound {
        /// Approval identifier.
        approval_id: String,
    },
    /// The approval has expired.
    #[error("approval {approval_id} expired")]
    Expired {
        /// Approval identifier.
        approval_id: String,
    },
    /// The approved object changed (version mismatch), so the old approval no longer applies.
    #[error("approval {approval_id} is stale (expected version {expected}, found {found})")]
    StaleVersion {
        /// Approval identifier.
        approval_id: String,
        /// Expected version.
        expected: u64,
        /// Version actually found.
        found: u64,
    },
    /// The approval status does not allow this operation.
    #[error("approval {approval_id} cannot move {from} -> {to}")]
    IllegalTransition {
        /// Approval identifier.
        approval_id: String,
        /// Current status.
        from: &'static str,
        /// Target status.
        to: &'static str,
    },
    /// The content digest does not match the approved one.
    #[error("content hash mismatch for approval {approval_id}")]
    HashMismatch {
        /// Approval identifier.
        approval_id: String,
    },
    /// Persistence rejected or could not complete the request.
    ///
    /// Carried transparently so conflict, unavailability and corruption are never reported
    /// as a missing approval.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// Resource-lock acquisition failed on the resume path.
    #[error(transparent)]
    Lock(#[from] LockError),
}

/// Memory and Context errors.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum MemoryError {
    /// The memory record does not exist.
    #[error("memory {memory_id} not found")]
    NotFound {
        /// Memory identifier.
        memory_id: String,
    },
    /// Content failed the data-loss-prevention policy.
    #[error("memory content failed DLP policy: {reason}")]
    DlpDenied {
        /// Why the policy denied the content.
        reason: String,
    },
    /// The memory store is unavailable.
    #[error("memory store unavailable: {reason}")]
    Unavailable {
        /// Why the store failed.
        reason: String,
    },
}

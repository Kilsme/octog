// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Foundational domain models: tracks, effort tiers, Task status and identifier types.
//!
//! These types are the shared vocabulary of the core. Port signatures, events and errors
//! may only use them or primitive types; they must not degrade into free-form strings or
//! `serde_json::Value` (spec §4.1, §4.6).

use std::fmt;

use serde::{Deserialize, Serialize};

/// Execution track.
///
/// The Interactive Track carries interactive short sessions (read-only workspace by default);
/// the Background Track carries long-running background work (holds resource locks, may enter
/// approval and recovery). Their locking, approval and recovery semantics differ, so the
/// two must not be mixed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Track {
    /// Interactive conversation track.
    Chat,
    /// Background task track.
    Task,
}

impl Track {
    /// Stable string form, used by logs, events and persistence.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Task => "task",
        }
    }
}

impl fmt::Display for Track {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Effort tier.
///
/// The order is the strength order: `Low < Medium < High`. `EffortRouter` relies on this
/// order to clamp results against the policy ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffortTier {
    /// Low: fast responses, for chit-chat and lightweight read-only work.
    Low,
    /// Medium: routine work, balancing quality against latency.
    Medium,
    /// High: complex work, where longer reasoning is acceptable.
    High,
}

impl EffortTier {
    /// Stable string form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    /// Returns the weaker of the two tiers; used for policy-ceiling clamping.
    pub const fn at_most(self, ceiling: Self) -> Self {
        if (self as u8) < (ceiling as u8) {
            self
        } else {
            ceiling
        }
    }
}

impl fmt::Display for EffortTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Task lifecycle status (spec §8).
///
/// `Completed` / `Failed` / `Cancelled` are terminal; `NeedsHumanCheck` is **not** terminal,
/// it is a suspended state that stops automatic execution and waits for a human decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskStatus {
    /// Created, not yet queued.
    Created,
    /// Waiting for the scheduler to allocate resources.
    Queued,
    /// Resources acquired, currently executing.
    Running,
    /// Waiting for human approval (holds no resource locks while waiting).
    WaitingApproval,
    /// Parked while non-terminal child Tasks run (holds no resource locks while waiting).
    WaitingChildren,
    /// Finished successfully (terminal).
    Completed,
    /// Finished with a failure (terminal).
    Failed,
    /// Cancelled (terminal).
    Cancelled,
    /// Cannot be proven safe to continue automatically; suspended pending human decision.
    NeedsHumanCheck,
}

impl TaskStatus {
    /// Every status, for exhaustive traversal by the state machine and tests.
    pub const ALL: [Self; 9] = [
        Self::Created,
        Self::Queued,
        Self::Running,
        Self::WaitingApproval,
        Self::WaitingChildren,
        Self::Completed,
        Self::Failed,
        Self::Cancelled,
        Self::NeedsHumanCheck,
    ];

    /// Stable string form, used by error messages, events and persistence.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::WaitingApproval => "waiting_approval",
            Self::WaitingChildren => "waiting_children",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::NeedsHumanCheck => "needs_human_check",
        }
    }

    /// Whether this is a terminal status. Terminal statuses have no outgoing edges.
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    /// Whether this status waits without holding resource locks (`WaitingApproval`,
    /// `WaitingChildren`).
    pub const fn is_waiting(&self) -> bool {
        matches!(self, Self::WaitingApproval | Self::WaitingChildren)
    }

    /// Whether this is the suspended state that waits for a human decision.
    ///
    /// A suspended status is not terminal, but the scheduler must not re-queue it on its own.
    pub const fn is_suspended(self) -> bool {
        matches!(self, Self::NeedsHumanCheck)
    }

    /// Parses the stable persisted string form.
    ///
    /// Unknown values are corruption rather than caller input: only this module owns the
    /// mapping between the enum and its persistence representation.
    pub fn parse(value: &str) -> Option<Self> {
        TaskStatus::ALL
            .into_iter()
            .find(|status| status.as_str() == value)
    }
}

impl Serialize for TaskStatus {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for TaskStatus {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown task status `{value}`")))
    }
}

impl fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Generates a `String`-backed newtype for a domain identifier.
///
/// Newtypes instead of bare `String` let Port signatures distinguish entities at the type
/// level without leaking storage or UUID-library details into the contracts (spec §4.6).
macro_rules! id_newtype {
    ($name:ident, $what:literal) => {
        #[doc = concat!("", $what, " identifier.")]
        ///
        /// Carries an opaque string only; how it is generated is decided by the caller
        /// (Phase 0 introduces no UUID dependency).
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            #[doc = concat!("Builds a ", stringify!($name), " from the given string.")]
            pub fn new(raw: impl Into<String>) -> Self {
                Self(raw.into())
            }

            /// Views the inner value as a string slice.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<&str> for $name {
            fn from(raw: &str) -> Self {
                Self::new(raw)
            }
        }
    };
}

id_newtype!(TaskId, "Task");

impl TaskId {
    /// Maximum size of a new task identifier in bytes (spec §8.0).
    pub const MAX_BYTES: usize = 255;

    /// Validate new identities without preventing reads of pre-existing records.
    pub fn is_valid(&self) -> bool {
        let value = self.as_str();
        value.len() <= Self::MAX_BYTES
            && value
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && !value.contains("__")
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    }
}

id_newtype!(SessionId, "Agent session");
id_newtype!(AttemptId, "Task attempt");
id_newtype!(OperationId, "Side-effect operation");
id_newtype!(OperationReviewId, "Operation review");
id_newtype!(ApprovalId, "Approval");
id_newtype!(MemoryId, "Memory record");

/// Retention execution attempt identifier supplied by the trusted host.
///
/// The identifier is opaque to the Runtime. The host is responsible for uniqueness and for
/// binding it to one sanitized plan and target-selection digest.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RetentionExecutionAttemptId(String);

impl RetentionExecutionAttemptId {
    /// Builds an execution attempt identifier.
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    /// Views the inner identifier.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RetentionExecutionAttemptId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for RetentionExecutionAttemptId {
    fn from(raw: &str) -> Self {
        Self::new(raw)
    }
}

/// Host-verified result of one retention execution attempt (spec Phase 11).
///
/// `Succeeded` and `Failed` require actual host verification. Any uncertain, partial,
/// cancelled, timed-out or crash-recovery case must be classified as `Unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum RetentionExecutionOutcome {
    /// The host verified the irreversible deletion completed.
    Succeeded,
    /// The host verified the deletion did not complete and retained failure evidence.
    Failed,
    /// The result is not proven; automatic retry and success inference are forbidden.
    Unknown,
}

impl RetentionExecutionOutcome {
    /// Every allowed outcome.
    pub const ALL: [Self; 3] = [Self::Succeeded, Self::Failed, Self::Unknown];

    /// Stable string form used at the result boundary.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "Succeeded",
            Self::Failed => "Failed",
            Self::Unknown => "Unknown",
        }
    }

    /// Parses the stable boundary string form.
    ///
    /// Missing or unknown values must be rejected by the caller; they never become success.
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|outcome| outcome.as_str() == value)
    }
}

impl fmt::Display for RetentionExecutionOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Human review status of an uncertain side-effect operation (spec §11.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum OperationReviewStatus {
    /// No human review has been persisted.
    Unreviewed,
    /// Evidence proves that the uncertain side effect succeeded.
    ConfirmedSuccess,
    /// Evidence proves that the uncertain side effect failed.
    ConfirmedFailure,
    /// A human decided not to continue chasing the uncertain side effect.
    ManuallyClosed,
}

impl OperationReviewStatus {
    /// Every status, for exhaustive traversal and tests.
    pub const ALL: [Self; 4] = [
        Self::Unreviewed,
        Self::ConfirmedSuccess,
        Self::ConfirmedFailure,
        Self::ManuallyClosed,
    ];

    /// Stable string form used by persistence and events.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unreviewed => "Unreviewed",
            Self::ConfirmedSuccess => "ConfirmedSuccess",
            Self::ConfirmedFailure => "ConfirmedFailure",
            Self::ManuallyClosed => "ManuallyClosed",
        }
    }

    /// Parses the stable persisted string form.
    ///
    /// Unknown values are corruption or invalid database contents; only this module owns the
    /// mapping between the enum and its persistence representation.
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|status| status.as_str() == value)
    }
}

impl fmt::Display for OperationReviewStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Human conclusion for an uncertain side-effect operation (spec §11.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum OperationReviewOutcome {
    /// Evidence proves that the uncertain side effect succeeded.
    ConfirmedSuccess,
    /// Evidence proves that the uncertain side effect failed.
    ConfirmedFailure,
    /// A human decided not to continue chasing the uncertain side effect.
    ManuallyClosed,
}

impl OperationReviewOutcome {
    /// Every outcome, for exhaustive traversal and tests.
    pub const ALL: [Self; 3] = [
        Self::ConfirmedSuccess,
        Self::ConfirmedFailure,
        Self::ManuallyClosed,
    ];

    /// Stable string form used by persistence and events.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ConfirmedSuccess => "ConfirmedSuccess",
            Self::ConfirmedFailure => "ConfirmedFailure",
            Self::ManuallyClosed => "ManuallyClosed",
        }
    }

    /// Parses the stable persisted string form.
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|outcome| outcome.as_str() == value)
    }
}

impl fmt::Display for OperationReviewOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Human-review evidence allowed by the Phase 8 contract (spec §11.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum OperationReviewEvidenceType {
    /// A read-only query against the external system.
    ReadOnlyExternalQuery,
    /// A query for the result of an explicitly idempotent side effect.
    IdempotentResultQuery,
    /// A human voucher bound to the operation context.
    HumanVoucher,
}

impl OperationReviewEvidenceType {
    /// Every evidence type, for exhaustive traversal and tests.
    pub const ALL: [Self; 3] = [
        Self::ReadOnlyExternalQuery,
        Self::IdempotentResultQuery,
        Self::HumanVoucher,
    ];

    /// Stable string form used by persistence and events.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnlyExternalQuery => "ReadOnlyExternalQuery",
            Self::IdempotentResultQuery => "IdempotentResultQuery",
            Self::HumanVoucher => "HumanVoucher",
        }
    }

    /// Parses the stable persisted string form.
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|evidence_type| evidence_type.as_str() == value)
    }
}

impl fmt::Display for OperationReviewEvidenceType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Trusted source of the retention-window origin (spec Phase 10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OperationRetentionWindowOrigin {
    /// A timestamp supplied by the Runtime's injected clock.
    InjectedClock {
        /// Epoch-millisecond origin timestamp.
        timestamp_millis: u64,
    },
    /// An immutable timestamp already persisted with a review.
    PersistedReviewTime {
        /// Epoch-millisecond origin timestamp.
        timestamp_millis: u64,
    },
}

/// Explicit erasure action for reviewed Operation payload references (spec Phase 10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OperationRetentionAction {
    /// Erase host-held payload references while retaining minimum review audit fields.
    EraseReferencedPayloads,
}

/// Kind of Engine behind an id (spec §2.2).
///
/// Engine ids are `<kind>:<name>`; the kind prefix is the only part the core may interpret.
/// Everything after the colon is chosen by the implementation and is never parsed here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineKind {
    /// External Agent CLI driven over the Agent Client Protocol.
    Acp,
    /// Model provider called over an OpenAI-compatible API.
    Llm,
}

impl EngineKind {
    /// Stable string form, used as the id prefix.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Acp => "acp",
            Self::Llm => "llm",
        }
    }

    /// Splits an engine id into its kind and name.
    ///
    /// Returns `None` for an id with no colon, an unknown kind prefix or an empty name, so a
    /// malformed id is rejected at registration time instead of failing on the first prompt.
    pub fn from_id(id: &str) -> Option<(Self, &str)> {
        let (kind, name) = id.split_once(':')?;
        if name.is_empty() {
            return None;
        }
        let kind = match kind {
            "acp" => Self::Acp,
            "llm" => Self::Llm,
            _ => return None,
        };
        Some((kind, name))
    }
}

impl fmt::Display for EngineKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Engine a Session is bound to, and how that binding came about.
///
/// The binding is decided when the Session is created and never changes afterwards (spec §2.2,
/// RFC 0012 §3). It is returned to the caller so routing is observable even when no event bus is
/// wired yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineBinding {
    /// Engine actually used by the Session.
    pub engine_id: String,
    /// Engine the routing configuration asked for.
    pub requested_engine_id: String,
    /// Why the requested Engine was replaced, when it was.
    pub fallback_reason: Option<String>,
}

impl EngineBinding {
    /// Whether this binding came from the fallback path.
    pub fn is_fallback(&self) -> bool {
        self.fallback_reason.is_some()
    }
}

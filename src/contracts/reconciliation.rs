// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Read-only evidence for operations interrupted by a restart (RFC 0095, part B).
//!
//! Snapshots and evidence intentionally omit Debug. Their correlation keys and raw external
//! identifiers may not enter diagnostics.

use super::errors::StorageError;
use super::models::{AttemptId, OperationId, TaskId};

/// A candidate for a single lookup. It confers no authority to commit a review.
#[derive(Clone, PartialEq, Eq)]
pub struct Candidate {
    /// Operation with an unreviewed Unknown result.
    pub operation_id: OperationId,
    /// Task suspended solely because this operation is uncertain.
    pub task_id: TaskId,
    /// Owner of the original execution.
    pub attempt_id: AttemptId,
    /// Normalized tool name.
    pub tool_name: String,
    /// Digest of the original arguments.
    pub args_hash: String,
    /// Local key, insufficient on its own to prove an external request.
    pub idempotency_key: String,
    /// Original creation time, in epoch milliseconds.
    pub created_at_millis: i64,
    /// Sequence of the suspension event, rechecked when committing.
    pub suspension_seq: i64,
}

/// Supplies a bounded snapshot in ascending creation time and operation ID order.
#[async_trait::async_trait]
pub trait CandidateSource: Send + Sync {
    /// Selects only eligible operations for declared tools after startup recovery commits.
    async fn candidates(
        &self,
        tools: &[String],
        limit: usize,
    ) -> Result<Vec<Candidate>, StorageError>;
}

/// Trusted record of the original request, independent of the lookup response.
#[derive(Clone, PartialEq, Eq)]
pub struct ExternalBinding {
    /// Original operation, ownership and argument identity.
    pub candidate: Candidate,
    /// Account in which the request was made.
    pub account: String,
    /// Specific external target of the original request.
    pub target: String,
    /// Correlation key proven to have been transmitted on the original request.
    pub transmitted_key: String,
}

/// Structured evidence, never the raw response. The runtime checks each condition separately.
#[derive(Clone, serde::Serialize)]
pub enum Evidence {
    /// The external system returned a receipt.
    Success {
        /// External receipt identifier.
        external_id: String,
        /// The adapter validated the ID and its provenance against the original binding.
        id_verified: bool,
        /// Number of distinct matches for this key.
        matches: usize,
        /// The receipt documents a completed, successful action.
        final_receipt: bool,
    },
    /// An explicit proof that the request never took effect. Empty lists do not qualify.
    Absent {
        /// The source is authoritative for the requested target.
        authoritative: bool,
        /// The query addressed this exact key.
        exact: bool,
        /// The result covers the entire original operation window.
        full_window: bool,
        /// The source's visibility delay has elapsed.
        visibility_elapsed: bool,
        /// No processing remains in flight.
        processing_excluded: bool,
        /// Retention expiry cannot explain the absence.
        expiry_excluded: bool,
        /// Deletion cannot explain the absence.
        deletion_excluded: bool,
        /// No delayed effect remains possible.
        late_effects_excluded: bool,
    },
    /// Unverified, ambiguous, or missing evidence, including ordinary empty results.
    Inconclusive,
}

/// Independently checked scope, health and completeness of one read-only response.
#[derive(Clone)]
pub struct Verification {
    /// The binding actually verified by the adapter.
    pub binding: ExternalBinding,
    /// The query had the correct authorization scope.
    pub authorized: bool,
    /// The query was healthy and the response well formed.
    pub healthy: bool,
    /// The query covered the necessary data without truncation.
    pub complete: bool,
    /// Evidence extracted from the result.
    pub evidence: Evidence,
}

/// Closed failure categories exclude raw service errors from the runtime and diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookupError {
    /// The read timed out.
    Timeout,
    /// Authentication was missing or rejected.
    Unauthorized,
    /// The service refused access.
    Forbidden,
    /// The service returned a server error.
    Server,
    /// A challenge interrupted the lookup.
    Captcha,
    /// The response could not be parsed safely.
    Malformed,
    /// Required data could not be selected.
    Selector,
    /// The transport failed.
    Transport,
}

/// A trusted, tool-specific reader. No tool, write, or review capability is supplied.
///
/// ```compile_fail,E0599
/// use octog::contracts::reconciliation::{ExternalBinding, SideEffectVerifier};
/// async fn replay(reader: &dyn SideEffectVerifier, binding: &ExternalBinding) {
///     reader.write(binding).await;
/// }
/// ```
#[async_trait::async_trait]
pub trait SideEffectVerifier: Send + Sync {
    /// Reads an immutable, preloaded attestation of transmission. Must be pure, nonblocking
    /// and free of I/O. Return None when the original binding cannot be established.
    fn binding(&self, candidate: &Candidate) -> Option<ExternalBinding>;

    /// Issues exactly one read. Implementations must validate response structure and ID
    /// provenance, forbid redirects, pagination and retries, and cancel the read on drop.
    async fn lookup(&self, binding: &ExternalBinding) -> Result<Verification, LookupError>;
}

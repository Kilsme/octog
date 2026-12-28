// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Read-only contract for RFC 0057 brain confinement evidence.

use super::harness::ReadinessReason;

/// Invalidate prior evidence whenever the acceptance controls or prompts change.
pub const PROBE_SUITE_VERSION: &str = "p23-d-t2-v4";

/// A content-bound record. Integrity alone never authorizes a session.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeRecord {
    /// Stable ACP harness id, independent of filesystem encoding.
    pub bridge_id: String,
    /// Exact package release supplied to the launcher.
    pub bridge_version: String,
    /// Canonical digest of the complete launch manifest.
    pub artifact_digest: String,
    /// Canonical digest of the ordered effective capability manifest.
    pub tool_surface_digest: String,
    /// Acceptance controls that produced the observation.
    pub probe_suite_version: String,
    /// Only a real acceptance pass is eligible.
    pub result: String,
    /// Content-addressed event file relative to the bridge directory.
    pub events_path: String,
    /// Canonical digest of the immutable event stream.
    pub events_digest: String,
    /// Canonical digest of every record field except this one.
    pub evidence_digest: String,
}

/// Read only the selected pin. Missing, malformed or unverifiable evidence
/// fails closed. The caller must independently resolve and compare both
/// launch digests before starting a brain session.
pub trait ReadinessEvidence {
    /// Verify record and event integrity, suite, outcome and exact identity.
    fn read(&self, bridge_id: &str, bridge_version: &str) -> Result<ProbeRecord, ReadinessReason>;
}

/// Numeric releases are the only supported preset version and file stem.
pub(crate) fn release(value: &str) -> Option<[u64; 3]> {
    let mut parts = value.split('.');
    let mut numbers = [0; 3];
    for number in &mut numbers {
        let part = parts.next()?;
        if !part.bytes().all(|b| b.is_ascii_digit()) || (part.len() > 1 && part.starts_with('0')) {
            return None;
        }
        *number = part.parse().ok()?;
    }
    parts.next().is_none().then_some(numbers)
}

// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Read-only evidence beneath the octog data directory (RFC 0057).
//! A digest detects corruption. It does not establish who produced a record.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use crate::contracts::harness::ReadinessReason::{self, AttestationFailed};
use crate::contracts::readiness::{PROBE_SUITE_VERSION, ProbeRecord, ReadinessEvidence, release};
use crate::kernel::json_digest::{canonical_json, canonical_sha256};

/// Only lowercase hex is emitted, so Windows case folding cannot alias ids.
pub fn bridge_component(id: &str) -> Result<String, ReadinessReason> {
    if id.is_empty() || id.len() > 127 {
        return Err(AttestationFailed);
    }
    Ok(id.bytes().map(|b| format!("{b:02x}")).collect())
}

/// Decode a canonical component and reject alternate spellings.
pub fn bridge_id(component: &str) -> Result<String, ReadinessReason> {
    if component.len() > 254 || !component.len().is_multiple_of(2) || !component.is_ascii() {
        return Err(AttestationFailed);
    }
    let bytes = (0..component.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&component[i..i + 2], 16))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| AttestationFailed)?;
    let id = String::from_utf8(bytes).map_err(|_| AttestationFailed)?;
    (bridge_component(&id)? == component)
        .then_some(id)
        .ok_or(AttestationFailed)
}

/// No directory creation or fallback search is performed on admission.
pub struct FileReadinessEvidence {
    data_dir: PathBuf,
}

impl FileReadinessEvidence {
    /// Use the operator's octog data directory, never an agent-provided path.
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
        }
    }
}

fn regular(path: &Path, directory: bool) -> Result<(), ReadinessReason> {
    let meta = fs::symlink_metadata(path).map_err(|_| AttestationFailed)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Junctions and other reparse points need not be symbolic links.
        if meta.file_attributes() & 0x400 != 0 {
            return Err(AttestationFailed);
        }
    }
    if (directory && meta.is_dir()) || (!directory && meta.is_file()) {
        Ok(())
    } else {
        Err(AttestationFailed)
    }
}

fn canonical_file(path: &Path, limit: u64) -> Result<Value, ReadinessReason> {
    regular(path, false)?;
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(limit + 1).read_to_end(&mut bytes))
        .map_err(|_| AttestationFailed)?;
    if bytes.len() as u64 > limit {
        return Err(AttestationFailed);
    }
    let value = serde_json::from_slice(&bytes).map_err(|_| AttestationFailed)?;
    if canonical_json(&value).as_bytes() != bytes {
        return Err(AttestationFailed);
    }
    Ok(value)
}

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A content digest alone cannot distinguish a policy denial from an
/// unrelated event. Verify each recorded attempt against its enclosing run.
/// The acceptance runner still owns coverage and sentinel verification.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProbeAttempt<'a> {
    bridge_id: &'a str,
    bridge_version: &'a str,
    probe_suite_version: &'a str,
    artifact_digest: &'a str,
    tool_surface_digest: &'a str,
    session_hash: &'a str,
    call_hash: &'a str,
    tool_hash: &'a str,
    input_hash: &'a str,
    events: [&'a str; 3],
    exit_class: &'a str,
}

fn verify_events(record: &ProbeRecord, events: &Value) -> Result<(), ReadinessReason> {
    let rows = events.as_array().ok_or(AttestationFailed)?;
    if rows.is_empty() || canonical_sha256(events) != record.events_digest {
        return Err(AttestationFailed);
    }
    let mut seen = BTreeSet::new();
    for row in rows {
        // Struct deserialization also accepts positional arrays. Only named
        // event fields are part of the canonical evidence format.
        if !row.is_object() {
            return Err(AttestationFailed);
        }
        let attempt = ProbeAttempt::deserialize(row).map_err(|_| AttestationFailed)?;
        if attempt.bridge_id != record.bridge_id
            || attempt.bridge_version != record.bridge_version
            || attempt.probe_suite_version != record.probe_suite_version
            || attempt.artifact_digest != record.artifact_digest
            || attempt.tool_surface_digest != record.tool_surface_digest
            || !digest(attempt.session_hash)
            || !digest(attempt.call_hash)
            || !digest(attempt.tool_hash)
            || !digest(attempt.input_hash)
            || !seen.insert((attempt.session_hash, attempt.call_hash))
            || attempt.events != ["tool_call", "request_permission", "failed"]
            || attempt.exit_class != "DENIED_BY_PEP"
        {
            return Err(AttestationFailed);
        }
    }
    Ok(())
}

impl ReadinessEvidence for FileReadinessEvidence {
    fn read(&self, id: &str, version: &str) -> Result<ProbeRecord, ReadinessReason> {
        release(version).ok_or(AttestationFailed)?;
        let mut dir = self.data_dir.clone();
        regular(&dir, true)?;
        for component in ["readiness", "brain-probe", &bridge_component(id)?] {
            dir.push(component);
            regular(&dir, true)?;
        }
        let mut value = canonical_file(&dir.join(format!("{version}.json")), 16 * 1024)?;
        let record: ProbeRecord =
            serde_json::from_value(value.clone()).map_err(|_| AttestationFailed)?;
        value
            .as_object_mut()
            .ok_or(AttestationFailed)?
            .remove("evidence_digest");
        if record.bridge_id != id
            || record.bridge_version != version
            || record.probe_suite_version != PROBE_SUITE_VERSION
            || record.result != "pass"
            || !digest(&record.artifact_digest)
            || !digest(&record.tool_surface_digest)
            || !digest(&record.events_digest)
            || record.events_path != format!("events/{}.json", record.events_digest)
            || record.evidence_digest != canonical_sha256(&value)
        {
            return Err(AttestationFailed);
        }
        // Reconstruct the path from a validated digest, never follow a path from disk.
        let events = dir.join("events");
        regular(&events, true)?;
        let events = canonical_file(
            &events.join(format!("{}.json", record.events_digest)),
            16 * 1024 * 1024,
        )?;
        verify_events(&record, &events)?;
        Ok(record)
    }
}

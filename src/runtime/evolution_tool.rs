// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 21 Tool offline tool validation (RFC 0268 section 3).
//!
//! A Tool request names a tool directory inside the data directory. The pipeline checks the file
//! types and the entry point **before** anything is spawned, digests the directory, runs the
//! entry point through the [`Sandbox`] Port without network access and with configured limits,
//! digests the directory again, and only then allows an explicit registration.
//!
//! Enforcement points:
//!
//! - A disallowed file type, a symlink or a missing/escaping entry point rejects the request
//!   without calling [`Sandbox::create`].
//! - The tool directory must resolve inside the data directory through components that are
//!   neither symlinks nor Windows reparse points; otherwise the request is rejected before
//!   [`Sandbox::create`], so nothing outside the data directory is ever mounted.
//! - The tool file is never executed on the host. An unavailable or failing Sandbox fails the
//!   request; there is no host fallback.
//! - A digest mismatch after validation moves the request to `NeedsHumanCheck`; nothing is
//!   registered.
//! - Registration requires a passed validation of the *current* directory content and is written
//!   through a temporary file plus rename, so a failed write leaves the previous registry
//!   untouched and no new entry behind.
//! - Revocation removes the entry and records an audited `Applied -> RolledBack` transition. If
//!   the ledger write fails after the registry changed, the registry is restored; when that
//!   compensation fails too, the request moves to `NeedsHumanCheck`, or
//!   [`ToolError::RecoveryRequired`] is returned when even that cannot be recorded.
//! - `stop` and `cleanup` are bounded: a hanging Docker never blocks the ledger record. When
//!   removal cannot be confirmed the request is `Failed{"sandbox cleanup unresolved"}`.
//! - A deadline that expires before `create` returns a container id is *not* recorded: the
//!   request stays `Validating` and [`ToolOutcome::Unresolved`] is returned, because the RFC 0268
//!   section 7 operator procedure finds the possibly affected requests by that status.
//! - A run that may have executed is re-digested before it is classified, so a timed-out or
//!   cancelled script that changed the directory is `NeedsHumanCheck{"tampered"}`, not `Failed`.
//!
//! Limitations: the directory is mounted read-write because the Port has no read-only mount, the
//! digest comparison is the compensating control; there is no file-size cap on the tool
//! directory, so the digest cost grows with its content.
//!
//! Lifecycle limits and non-goals:
//!
//! - When [`Sandbox::create`] exceeds the timeout, the container id never returns, so the
//!   container cannot be cleaned up by the Runtime. It is never guessed or reconciled
//!   automatically; the operator procedure in the RFC 0268 appendix on identifying and
//!   recovering leftover containers applies.
//! - Startup reconciliation of an interrupted registry/ledger handoff (process stopped between
//!   the registry rename and the ledger commit) is a non-goal of this module. A live caller is
//!   compensated and, when that fails, receives [`ToolError::RecoveryRequired`]; after a restart
//!   the disagreement (entry without `Applied`, or `Applied` without entry) must be
//!   reconciled by hand through the RFC 0268 appendix on reconciling the registry and the
//!   ledger (human steps, no automatic replay). Nothing here executes an orphaned entry.
//! - One validator instance owns one registry. The composition root builds exactly one per
//!   data directory; instances sharing a registry file are not serialized across processes.
//! - The Docker adapter buffers tool output on the host without a byte limit; bounding that
//!   collection is a change to the adapter Port and is out of scope here.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::contracts::errors::StorageError;
use crate::contracts::evolution::{
    EvolutionAuditEvent, EvolutionRecord, EvolutionRepository, EvolutionStatus, EvolutionTarget,
    EvolutionTier, RequestId,
};
use crate::contracts::sandbox::{Sandbox, SandboxConfig, SandboxError, SandboxHandle};
use crate::kernel::json_digest::{canonical_json, canonical_sha256};

/// Audit gate name recorded for every Tool validation step.
pub const TOOL_GATE: &str = "tool_sandbox";

/// Sanitized detail recorded when the directory changed during validation.
pub const TAMPERED_DETAIL: &str = "tampered";

/// Sanitized reason recorded when the registry was written but the `Applied` row was not.
pub const REGISTER_LEDGER_FAILED: &str = "registry written but ledger update failed";

/// Sanitized reason recorded when the entry was removed but the `RolledBack` row was not.
pub const REVOKE_LEDGER_FAILED: &str = "registry entry removed but ledger update failed";

/// Mount point of the tool directory inside the Sandbox.
const WORKSPACE_MOUNT: &str = "/workspace";

/// Registry file suffix used while writing; renamed over the registry on success.
const TEMP_SUFFIX: &str = ".tmp";

/// File extensions a Tool tool directory may contain, mapped to the container interpreter that
/// runs the entry point.
const ALLOWED_EXTENSIONS: [(&str, &str); 4] = [
    ("py", "/usr/bin/python3"),
    ("sh", "/bin/sh"),
    ("ps1", "/usr/bin/pwsh"),
    ("js", "/usr/bin/node"),
];

/// Failures of the Tool pipeline that are not a request outcome.
///
/// Reasons are sanitized: no full host path, no tool output.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ToolError {
    /// The request is not a Tool tool request.
    #[error("request is not a Tool tool request")]
    NotAToolRequest,
    /// The tool directory does not exist or escapes the data directory.
    #[error("tool directory is missing or outside the data directory")]
    InvalidDirectory,
    /// A file outside the type allow-list, including symlinks and files without an extension.
    #[error("disallowed file type: {relative_path}")]
    DisallowedFileType {
        /// Directory-relative path of the offending file.
        relative_path: String,
    },
    /// The entry point is missing, escapes the directory or has a disallowed type.
    #[error("invalid entry point: {reason}")]
    InvalidEntryPoint {
        /// Sanitized reason.
        reason: &'static str,
    },
    /// A filesystem operation on the tool directory or registry failed.
    #[error("tool file system operation failed: {operation}")]
    Io {
        /// Operation that failed, without the path.
        operation: &'static str,
    },
    /// The ledger rejected a transition or is unavailable.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// Registration was requested without a passed validation of the current content.
    #[error("request has no passed Tool validation for the current directory digest")]
    NotValidated,
    /// The request is already registered.
    #[error("request is already registered")]
    AlreadyRegistered,
    /// The request has no registry entry to revoke.
    #[error("request is not registered")]
    NotRegistered,
    /// Revocation needs an `Applied` request; other statuses are handled by a human.
    #[error("request is not applied")]
    NotApplied,
    /// The configured registry would live outside the data directory or behind a link.
    #[error("tool registry must resolve inside the data directory without links")]
    RegistryOutsideDataDir,
    /// The registry would be written inside the directory being validated.
    #[error("tool directory contains the tool registry")]
    RegistryInsideDirectory,
    /// A file below the tool directory has no UTF-8 relative path, so it cannot be checked.
    #[error("tool directory contains a file whose path cannot be represented")]
    UnrepresentablePath,
    /// The registry and the ledger disagree and no durable signal could be recorded.
    ///
    /// Not retryable: a retry sees `AlreadyRegistered` / `NotApplied` / `NotRegistered`
    /// without repairing anything. The RFC 0268 operator procedure must reconcile the entry
    /// and the request status by hand.
    #[error("registry and ledger disagree for request {request_id}; manual recovery is required")]
    RecoveryRequired {
        /// Request whose registry entry and ledger status disagree.
        request_id: String,
        /// The ledger error that started the compensation.
        ledger: Box<StorageError>,
        /// How the registry disagrees with the ledger.
        drift: RegistryDrift,
        /// The error of the `NeedsHumanCheck` write that also failed.
        audit: Box<StorageError>,
    },
    /// The registry file is not canonical JSON.
    #[error("tool registry is not valid JSON")]
    CorruptRegistry,
}

/// How the registry disagrees with the ledger after a failed compensation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryDrift {
    /// A registration entry exists while the request is not `Applied`.
    EntryWithoutApplied,
    /// No entry exists while the request is still `Applied`.
    EntryAbsentWhileApplied,
}

/// Sandbox limits and time budget applied to one validation.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolLimits {
    image: String,
    cpu_count: f64,
    memory_bytes: u64,
    process_limit: u32,
    timeout_millis: u64,
    stop_budget: Duration,
    cleanup_budget: Duration,
}

impl ToolLimits {
    /// Creates the limits; the Sandbox adapter rejects non-positive values at `create`.
    pub fn new(cpu_count: f64, memory_bytes: u64, process_limit: u32, timeout_millis: u64) -> Self {
        Self {
            // No `evolution.tool` key selects an image; the Port default applies (RFC 0268 v2).
            image: SandboxConfig::default().image,
            cpu_count,
            memory_bytes,
            process_limit,
            timeout_millis,
            stop_budget: Duration::from_millis(STOP_BUDGET_MILLIS),
            cleanup_budget: Duration::from_millis(CLEANUP_BUDGET_MILLIS),
        }
    }

    /// Overrides the bounded waits for `stop` and `cleanup` (mainly for tests).
    pub fn with_cleanup_budgets(mut self, stop_budget: Duration, cleanup_budget: Duration) -> Self {
        self.stop_budget = stop_budget;
        self.cleanup_budget = cleanup_budget;
        self
    }

    fn stop_budget(&self) -> Duration {
        self.stop_budget
    }

    fn cleanup_budget(&self) -> Duration {
        self.cleanup_budget
    }

    fn sandbox_config(
        &self,
        directory: &Path,
        entry_command_path: &str,
    ) -> Result<SandboxConfig, ToolError> {
        let (_, interpreter) = interpreter_for(entry_command_path)?;
        Ok(SandboxConfig {
            image: self.image.clone(),
            workspace: directory.to_string_lossy().into_owned(),
            command: vec![
                interpreter.to_string(),
                format!("{WORKSPACE_MOUNT}/{entry_command_path}"),
            ],
            cpu_count: self.cpu_count,
            memory_bytes: self.memory_bytes,
            process_limit: self.process_limit,
            allow_network: false,
        })
    }
}

/// Outcome of one validation; `Passed` is not terminal and still needs registration, and
/// `Unresolved` is not terminal either: the ledger stays `Validating` for the operator procedure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolOutcome {
    /// Validation passed; `digest` is the canonical directory digest that registration binds to.
    Passed {
        /// Canonical digest of the validated directory.
        digest: String,
    },
    /// Refused by the type or entry allow-list; nothing was spawned.
    Rejected {
        /// Sanitized reason recorded in the audit.
        reason: String,
    },
    /// The validation failed; no host fallback was attempted.
    Failed {
        /// Sanitized reason recorded in the audit.
        reason: String,
    },
    /// The directory changed during validation; a human must inspect it.
    NeedsHumanCheck,
    /// The Sandbox deadline expired (or cancellation arrived) before `create` returned a
    /// container id. Nothing is recorded and the request stays `Validating`; the RFC 0268
    /// section 7 operator procedure identifies possibly affected requests by that status.
    Unresolved {
        /// Sanitized reason for the caller's log.
        reason: String,
    },
}

/// Result of the bounded stop + remove sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CleanupOutcome {
    /// Docker confirmed the container is gone.
    Removed,
    /// Docker did not confirm removal; the container may still exist.
    Unresolved,
}

/// Audit reason when Docker could not confirm removal.
pub const CLEANUP_UNRESOLVED: &str = "sandbox cleanup unresolved";
/// Default upper bound for the `stop` attempt.
const STOP_BUDGET_MILLIS: u64 = 15_000;
/// Default upper bound for the `cleanup` attempt, independent of the validation deadline.
const CLEANUP_BUDGET_MILLIS: u64 = 30_000;
/// Reason when the deadline expired before a container id arrived.
pub const UNRESOLVED_CREATE_TIMEOUT: &str =
    "sandbox create timed out before a container id was returned";
/// Reason when cancellation arrived before a container id arrived.
pub const UNRESOLVED_CANCELLED: &str =
    "sandbox create was cancelled before a container id was returned";

/// One entry of `tools/registry.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryEntry {
    /// Request that produced the entry.
    pub request_id: String,
    /// Canonical directory digest the validation bound.
    pub digest: String,
    /// Entry point relative to the tool directory.
    pub entry_point: String,
}

/// Tool validation, registration and revocation pipeline.
///
/// Registration is serialized per pipeline instance so the fixed temporary file name is safe.
pub struct ToolValidator {
    repository: Arc<dyn EvolutionRepository>,
    sandbox: Arc<dyn Sandbox>,
    data_dir: PathBuf,
    limits: ToolLimits,
    registry_path: PathBuf,
    registry_write: Mutex<()>,
}

impl std::fmt::Debug for ToolValidator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolValidator")
            .field("data_dir", &self.data_dir)
            .field("limits", &self.limits)
            .field("registry_path", &self.registry_path)
            .finish_non_exhaustive()
    }
}

impl ToolValidator {
    /// Creates a validator bound to one data directory and one Sandbox, with the registry at
    /// `<data_dir>/tools/registry.json` (RFC 0268 section 3).
    pub fn new(
        repository: Arc<dyn EvolutionRepository>,
        sandbox: Arc<dyn Sandbox>,
        data_dir: impl Into<PathBuf>,
        limits: ToolLimits,
    ) -> Self {
        Self {
            repository,
            sandbox,
            data_dir: normalize_lexical(&absolute(&data_dir.into())),
            limits,
            registry_path: PathBuf::from("tools").join("registry.json"),
            registry_write: Mutex::new(()),
        }
    }

    /// Sets the registry location to a path relative to the data directory.
    pub fn with_registry_path(mut self, relative: impl AsRef<Path>) -> Self {
        self.registry_path = relative.as_ref().to_path_buf();
        self
    }

    /// Absolute registry path derived from the data directory.
    pub fn registry_path(&self) -> PathBuf {
        self.data_dir.join(&self.registry_path)
    }

    /// Validates a Tool request that is in `Requested`.
    ///
    /// Enforcement point: every outcome but `Passed` is a terminal ledger status written in the
    /// same transaction as its audit event. `Err` is returned only when the ledger could not
    /// record the outcome; the caller must then treat the request as unresolved.
    pub async fn validate(
        &self,
        request_id: &RequestId,
        token: &CancellationToken,
    ) -> Result<ToolOutcome, ToolError> {
        // The registry location is validated before anything runs, so a misconfigured override
        // is refused without a sandbox round-trip.
        self.contained_registry_path()?;
        let record = self.repository.get(request_id).await?;
        let (directory_rel, entry_point) = tool_target(&record)?;
        self.repository
            .record_status(
                request_id,
                EvolutionStatus::Requested,
                EvolutionTier::Tool,
                &record.request.target,
                EvolutionStatus::Validating,
                EvolutionAuditEvent::ValidationStarted {
                    gate: Some(TOOL_GATE.to_string()),
                },
                now_millis(),
            )
            .await?;

        let reject = |reason: &'static str| ToolOutcome::Rejected {
            reason: reason.to_string(),
        };
        let directory = match resolve_directory(&self.data_dir, directory_rel) {
            Ok(directory) => directory,
            Err(reason) => {
                return self
                    .finish(
                        request_id,
                        &record.request.target,
                        EvolutionStatus::Rejected,
                        reject(reason),
                    )
                    .await;
            }
        };
        // The registry would be written inside the mounted directory and make the digest stale.
        if self.registry_inside(&directory) {
            return self
                .finish(
                    request_id,
                    &record.request.target,
                    EvolutionStatus::Rejected,
                    reject("tool directory contains the tool registry"),
                )
                .await;
        }
        let checked_entry = match check_entry_point(&directory, entry_point) {
            Ok(path) => path,
            Err(_) => {
                return self
                    .finish(
                        request_id,
                        &record.request.target,
                        EvolutionStatus::Rejected,
                        reject("entry point missing or outside the allow-list"),
                    )
                    .await;
            }
        };
        let entry_command_path = match relative_path(&directory, &checked_entry) {
            Ok(relative) => relative,
            Err(_) => {
                return self
                    .finish(
                        request_id,
                        &record.request.target,
                        EvolutionStatus::Rejected,
                        reject("entry point path cannot be represented"),
                    )
                    .await;
            }
        };
        if let Err(error) = check_file_types(&directory) {
            return self
                .finish(
                    request_id,
                    &record.request.target,
                    EvolutionStatus::Rejected,
                    ToolOutcome::Rejected {
                        reason: error.to_string(),
                    },
                )
                .await;
        }

        let before = match digest_directory(&directory) {
            Ok(digest) => digest,
            Err(_) => {
                return self
                    .fail(
                        request_id,
                        &record.request.target,
                        "directory digest failed",
                    )
                    .await;
            }
        };

        let config = match self.limits.sandbox_config(&directory, &entry_command_path) {
            Ok(config) => config,
            Err(_) => {
                return self
                    .finish(
                        request_id,
                        &record.request.target,
                        EvolutionStatus::Rejected,
                        reject("entry point missing or outside the allow-list"),
                    )
                    .await;
            }
        };
        let started = tokio::time::Instant::now();
        let budget = Duration::from_millis(self.limits.timeout_millis);
        let mut handle: Option<SandboxHandle> = None;
        let run = {
            let sandbox = self.sandbox.as_ref();
            let handle = &mut handle;
            async move {
                let created = sandbox.create(&config).await?;
                *handle = Some(created.clone());
                sandbox.start(&created).await?;
                sandbox.execute(&created).await
            }
        };
        let result = tokio::select! {
            biased;
            _ = token.cancelled() => Err(RunFailure::Cancelled),
            outcome = tokio::time::timeout(budget, run) => match outcome {
                Ok(Ok(execution)) => Ok(execution),
                Ok(Err(error)) => Err(RunFailure::Sandbox(error)),
                Err(_) => Err(RunFailure::Timeout),
            },
        };

        // A deadline that expired before `create` returned a container id leaves a container the
        // Runtime cannot name. RFC 0268 section 7 reserves that case for the operator procedure,
        // which matches mounts of requests still in `Validating`: nothing is recorded here.
        let unresolved_create =
            handle.is_none() && matches!(result, Err(RunFailure::Timeout | RunFailure::Cancelled));
        if unresolved_create {
            return Ok(ToolOutcome::Unresolved {
                reason: match result {
                    Err(RunFailure::Cancelled) => UNRESOLVED_CANCELLED,
                    _ => UNRESOLVED_CREATE_TIMEOUT,
                }
                .to_string(),
            });
        }

        if let Some(created) = handle.as_ref() {
            let remaining = budget.saturating_sub(started.elapsed());
            // On the timeout/cancellation branch the deadline is already spent, so `stop` gets
            // its own budget: `docker rm` refuses a running container, and a skipped stop would
            // leave it running. Otherwise `stop` shares what is left of the deadline.
            let stop_budget = if matches!(result, Err(RunFailure::Timeout | RunFailure::Cancelled))
            {
                self.limits.stop_budget()
            } else {
                remaining.min(self.limits.stop_budget())
            };
            if self.cleanup(created, stop_budget).await == CleanupOutcome::Unresolved {
                // The container may still exist; the RFC 0268 leftover-container procedure
                // applies. The request is recorded as failed, not left in `Validating`.
                return self
                    .fail(request_id, &record.request.target, CLEANUP_UNRESOLVED)
                    .await;
            }
        }

        // The entry point may have run (a handle existed), so the directory is re-digested
        // before the run is classified: a changed directory is uncertain, never merely failed.
        let tampered = digest_directory(&directory).ok().as_deref() != Some(before.as_str());
        if tampered {
            return self
                .finish(
                    request_id,
                    &record.request.target,
                    EvolutionStatus::NeedsHumanCheck,
                    ToolOutcome::NeedsHumanCheck,
                )
                .await;
        }
        let interrupted = if token.is_cancelled() {
            Some("cancelled")
        } else {
            match &result {
                Err(RunFailure::Timeout) => Some("timeout"),
                Err(RunFailure::Cancelled) => Some("cancelled"),
                _ => None,
            }
        };
        if let Some(reason) = interrupted {
            return self.fail(request_id, &record.request.target, reason).await;
        }
        let execution = match result {
            Ok(execution) => execution,
            Err(RunFailure::Sandbox(error)) => {
                return self
                    .fail(
                        request_id,
                        &record.request.target,
                        sanitized_sandbox_reason(&error),
                    )
                    .await;
            }
            Err(_) => unreachable!("timeout and cancellation are handled above"),
        };
        if execution.exit_code != 0 {
            // Tool output is never written to the audit.
            return self
                .fail(
                    request_id,
                    &record.request.target,
                    &format!("entry point exited with code {}", execution.exit_code),
                )
                .await;
        }
        self.repository
            .record_status(
                request_id,
                EvolutionStatus::Validating,
                EvolutionTier::Tool,
                &record.request.target,
                EvolutionStatus::Validating,
                EvolutionAuditEvent::ValidationFinished {
                    gate: Some(TOOL_GATE.to_string()),
                    passed: true,
                    detail: Some(before.clone()),
                },
                now_millis(),
            )
            .await?;
        Ok(ToolOutcome::Passed { digest: before })
    }

    async fn finish(
        &self,
        request_id: &RequestId,
        target: &EvolutionTarget,
        next: EvolutionStatus,
        outcome: ToolOutcome,
    ) -> Result<ToolOutcome, ToolError> {
        let (passed, detail) = match &outcome {
            ToolOutcome::Rejected { reason } | ToolOutcome::Failed { reason } => {
                (false, reason.clone())
            }
            ToolOutcome::NeedsHumanCheck => (false, TAMPERED_DETAIL.to_string()),
            ToolOutcome::Passed { digest } => (true, digest.clone()),
            ToolOutcome::Unresolved { reason } => (false, reason.clone()),
        };
        let event = match next {
            EvolutionStatus::Failed => EvolutionAuditEvent::Failed {
                reason: detail.clone(),
            },
            _ => EvolutionAuditEvent::ValidationFinished {
                gate: Some(TOOL_GATE.to_string()),
                passed,
                detail: Some(detail),
            },
        };
        self.repository
            .record_status(
                request_id,
                EvolutionStatus::Validating,
                EvolutionTier::Tool,
                target,
                next,
                event,
                now_millis(),
            )
            .await?;
        Ok(outcome)
    }

    async fn fail(
        &self,
        request_id: &RequestId,
        target: &EvolutionTarget,
        reason: &str,
    ) -> Result<ToolOutcome, ToolError> {
        self.finish(
            request_id,
            target,
            EvolutionStatus::Failed,
            ToolOutcome::Failed {
                reason: reason.to_string(),
            },
        )
        .await
    }

    /// Stops and removes the container with bounded waits, so a hanging Docker never blocks
    /// the ledger record or the return. `stop` gets at most `stop_budget` (what is left of the
    /// validation deadline, capped); `cleanup` always runs afterwards with its own fixed budget.
    async fn cleanup(&self, handle: &SandboxHandle, stop_budget: Duration) -> CleanupOutcome {
        let _ = tokio::time::timeout(stop_budget, self.sandbox.stop(handle)).await;
        match tokio::time::timeout(self.limits.cleanup_budget(), self.sandbox.cleanup(handle)).await
        {
            Ok(Ok(_)) => CleanupOutcome::Removed,
            Ok(Err(_)) | Err(_) => CleanupOutcome::Unresolved,
        }
    }

    /// Whether the registry file would live inside `directory` (or be `directory` itself).
    fn registry_inside(&self, directory: &Path) -> bool {
        self.registry_path().starts_with(directory)
    }

    /// Registers a validated tool in the configured registry.
    ///
    /// Enforcement point: the request must still be `Validating`, its last audit event must be a
    /// passed Tool validation whose recorded digest equals `digest`, and the directory must still
    /// hash to `digest`. Otherwise nothing is written. If the ledger cannot record `Applied`,
    /// the new entry is removed again; a request whose compensation fails goes to
    /// `NeedsHumanCheck`, or yields [`ToolError::RecoveryRequired`] when even that cannot be
    /// recorded.
    pub async fn register(&self, request_id: &RequestId, digest: &str) -> Result<(), ToolError> {
        let _guard = self.registry_write.lock().await;
        let registry_path = self.contained_registry_path()?;
        let record = self.repository.get(request_id).await?;
        let (directory_rel, entry_point) = tool_target(&record)?;
        if record.status != EvolutionStatus::Validating {
            return Err(ToolError::NotValidated);
        }
        let audit = self.repository.list_audit(request_id).await?;
        let passed_digest = match audit.last() {
            Some(EvolutionAuditEvent::ValidationFinished {
                gate: Some(gate),
                passed: true,
                detail: Some(detail),
            }) if gate == TOOL_GATE => detail,
            _ => return Err(ToolError::NotValidated),
        };
        if passed_digest != digest {
            return Err(ToolError::NotValidated);
        }
        let directory = resolve_directory(&self.data_dir, directory_rel)
            .map_err(|_| ToolError::InvalidDirectory)?;
        if digest_directory(&directory)? != digest {
            return Err(ToolError::NotValidated);
        }
        if self.registry_inside(&directory) {
            return Err(ToolError::RegistryInsideDirectory);
        }

        let mut entries = load_registry(&registry_path)?;
        let registry_existed = registry_path.exists();
        if entries.contains_key(request_id.as_str()) {
            return Err(ToolError::AlreadyRegistered);
        }
        let previous = entries.clone();
        entries.insert(
            request_id.as_str().to_string(),
            RegistryEntry {
                request_id: request_id.as_str().to_string(),
                digest: digest.to_string(),
                entry_point: entry_point.to_string(),
            },
        );
        write_registry(&registry_path, &entries)?;
        if let Err(error) = self
            .repository
            .record_status(
                request_id,
                EvolutionStatus::Validating,
                EvolutionTier::Tool,
                &record.request.target,
                EvolutionStatus::Applied,
                EvolutionAuditEvent::Applied {
                    digest_or_commit: digest.to_string(),
                },
                now_millis(),
            )
            .await
        {
            return Err(self
                .compensate(
                    request_id,
                    &record.request.target,
                    EvolutionStatus::Validating,
                    RegistryRestore {
                        path: &registry_path,
                        existed: registry_existed,
                        entries: &previous,
                    },
                    Compensation {
                        reason: REGISTER_LEDGER_FAILED,
                        drift: RegistryDrift::EntryWithoutApplied,
                    },
                    error,
                )
                .await);
        }
        Ok(())
    }

    /// Removes the request's entry from the registry and records `Applied -> RolledBack`.
    ///
    /// Enforcement point: the request must be `Applied`; the entry is removed first and, if the
    /// ledger cannot record the rollback, restored again. When that restoration fails the entry
    /// stays **absent** while the request is still `Applied`: the request goes to
    /// `NeedsHumanCheck` when the ledger accepts that, otherwise [`ToolError::RecoveryRequired`]
    /// is returned for the RFC 0268 operator procedure.
    pub async fn revoke(&self, request_id: &RequestId) -> Result<(), ToolError> {
        let _guard = self.registry_write.lock().await;
        let registry_path = self.contained_registry_path()?;
        let record = self.repository.get(request_id).await?;
        if record.status != EvolutionStatus::Applied {
            return Err(ToolError::NotApplied);
        }
        let mut entries = load_registry(&registry_path)?;
        let Some(entry) = entries.remove(request_id.as_str()) else {
            return Err(ToolError::NotRegistered);
        };
        write_registry(&registry_path, &entries)?;
        if let Err(error) = self
            .repository
            .record_status(
                request_id,
                EvolutionStatus::Applied,
                EvolutionTier::Tool,
                &record.request.target,
                EvolutionStatus::RolledBack,
                EvolutionAuditEvent::RolledBack {
                    commit: entry.digest.clone(),
                },
                now_millis(),
            )
            .await
        {
            let mut restored = entries.clone();
            restored.insert(request_id.as_str().to_string(), entry);
            return Err(self
                .compensate(
                    request_id,
                    &record.request.target,
                    EvolutionStatus::Applied,
                    RegistryRestore {
                        path: &registry_path,
                        existed: true,
                        entries: &restored,
                    },
                    Compensation {
                        reason: REVOKE_LEDGER_FAILED,
                        drift: RegistryDrift::EntryAbsentWhileApplied,
                    },
                    error,
                )
                .await);
        }
        Ok(())
    }

    /// The registry and the ledger must agree on every exit path: after a ledger failure the
    /// registry is restored; if that fails the request is recorded as `NeedsHumanCheck`; if
    /// that fails too the disagreement is returned typed, because a retry cannot repair it.
    async fn compensate(
        &self,
        request_id: &RequestId,
        target: &EvolutionTarget,
        from: EvolutionStatus,
        restore: RegistryRestore<'_>,
        compensation: Compensation,
        error: StorageError,
    ) -> ToolError {
        if restore.apply() {
            return error.into();
        }
        match self
            .repository
            .record_status(
                request_id,
                from,
                EvolutionTier::Tool,
                target,
                EvolutionStatus::NeedsHumanCheck,
                EvolutionAuditEvent::NeedsHumanCheck {
                    reason: compensation.reason.to_string(),
                },
                now_millis(),
            )
            .await
        {
            // The ledger durably flags the request; a retry will be refused by status, so the
            // bare ledger error cannot be mistaken for progress.
            Ok(()) => error.into(),
            Err(audit_error) => ToolError::RecoveryRequired {
                request_id: request_id.as_str().to_string(),
                ledger: Box::new(error),
                drift: compensation.drift,
                audit: Box::new(audit_error),
            },
        }
    }

    /// The registry location, proven to live inside the data directory through components that
    /// are neither links nor reparse points.
    ///
    /// Enforcement point for every registry read, write and compensation: `with_registry_path`
    /// cannot move the registry outside the data directory, lexically or through a link.
    fn contained_registry_path(&self) -> Result<PathBuf, ToolError> {
        let relative = &self.registry_path;
        let outside = || ToolError::RegistryOutsideDataDir;
        if relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(outside());
        }
        let target = normalize_lexical(&self.data_dir.join(relative));
        if target == self.data_dir || !target.starts_with(&self.data_dir) {
            return Err(outside());
        }
        let mut current = self.data_dir.clone();
        for component in relative.components() {
            if let Component::Normal(part) = component {
                current.push(part);
            }
            match fs::symlink_metadata(&current) {
                Ok(metadata) if is_link(&metadata) => return Err(outside()),
                Ok(metadata) if current == target || metadata.is_dir() => {}
                Ok(_) => return Err(outside()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return Err(outside()),
            }
        }
        Ok(target)
    }
}

/// What a failed ledger write leaves behind and how to describe it in the audit.
struct Compensation {
    reason: &'static str,
    drift: RegistryDrift,
}

/// The registry state to put back when a ledger write fails after the registry changed:
/// either the previous entries, or absence when no registry existed before.
struct RegistryRestore<'a> {
    path: &'a Path,
    existed: bool,
    entries: &'a BTreeMap<String, RegistryEntry>,
}

impl RegistryRestore<'_> {
    fn apply(&self) -> bool {
        if self.existed {
            write_registry(self.path, self.entries).is_ok()
        } else {
            fs::remove_file(self.path).is_ok()
        }
    }
}

/// How the Sandbox run ended without a result.
enum RunFailure {
    Timeout,
    Cancelled,
    Sandbox(SandboxError),
}

fn sanitized_sandbox_reason(error: &SandboxError) -> &'static str {
    match error {
        SandboxError::Unavailable { .. } => "sandbox unavailable",
        SandboxError::InvalidConfig { .. } => "invalid sandbox configuration",
        SandboxError::Failed { .. } | SandboxError::NotFound { .. } => "sandbox operation failed",
    }
}

fn now_millis() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis())
            .unwrap_or_default(),
    )
    .unwrap_or_default()
}

fn tool_target(record: &EvolutionRecord) -> Result<(&str, &str), ToolError> {
    match (&record.request.tier, &record.request.target) {
        (
            EvolutionTier::Tool,
            EvolutionTarget::Tool {
                directory,
                entry_point,
            },
        ) => Ok((directory, entry_point)),
        _ => Err(ToolError::NotAToolRequest),
    }
}

/// Makes a path absolute against the current directory without touching the file system.
fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir().unwrap_or_default().join(path)
}

/// Removes `.` and `..` components lexically, the same way the configuration loader does.
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Whether link metadata (never followed) is a symlink or a Windows reparse point.
fn is_link(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        // `FILE_ATTRIBUTE_REPARSE_POINT`; every reparse type is rejected, not classified.
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Lists the regular files below `directory`, recursing into subdirectories, rejecting links
/// (symlinks and Windows reparse points) and non-regular files anywhere in the tree.
///
/// Paths are directory-relative with `/` separators on every OS, so the digest input does not
/// depend on the platform.
fn walk(directory: &Path) -> Result<Vec<(String, PathBuf)>, ToolError> {
    fn visit(
        root: &Path,
        current: &Path,
        files: &mut Vec<(String, PathBuf)>,
    ) -> Result<(), ToolError> {
        let read_error = || ToolError::Io {
            operation: "read tool directory",
        };
        let mut children = fs::read_dir(current)
            .map_err(|_| read_error())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| read_error())?;
        children.sort_by_key(|entry| entry.file_name());
        for child in children {
            let path = child.path();
            // `symlink_metadata` never follows the link, so a linked directory is seen as a link.
            let metadata = fs::symlink_metadata(&path).map_err(|_| read_error())?;
            if is_link(&metadata) || !metadata.is_dir() && !metadata.is_file() {
                // The name is never echoed: it may not even be valid UTF-8.
                let relative = relative_path(root, &path).unwrap_or_default();
                return Err(disallowed(&relative));
            }
            if metadata.is_dir() {
                visit(root, &path, files)?;
            } else {
                // A file the manifest cannot name must not be skipped: Docker would still
                // mount it, so the submission is refused instead.
                let relative = relative_path(root, &path)?;
                files.push((relative, path));
            }
        }
        Ok(())
    }

    let mut files = Vec::new();
    visit(directory, directory, &mut files)?;
    files.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(files)
}

/// Resolves a request directory under the data directory without following links.
///
/// The joined path is normalized lexically and must stay strictly inside `data_dir`; then every
/// existing component below `data_dir` must be a directory that is neither a symlink nor a
/// reparse point. `:` is refused because Docker's `--volume` uses it as a separator. Anything
/// else yields a sanitized reason, so nothing is mounted.
fn resolve_directory(data_dir: &Path, relative: &str) -> Result<PathBuf, &'static str> {
    const OUTSIDE: &str = "tool directory missing or outside the data directory";
    if relative.contains(':') {
        return Err("tool directory contains a ':' component");
    }
    if Path::new(relative).is_absolute() {
        return Err(OUTSIDE);
    }
    let target = normalize_lexical(&data_dir.join(relative));
    if target == data_dir || !target.starts_with(data_dir) {
        return Err(OUTSIDE);
    }
    let mut current = data_dir.to_path_buf();
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(part) => current.push(part),
            _ => return Err(OUTSIDE),
        }
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.is_dir() && !is_link(&metadata) => {}
            _ => return Err(OUTSIDE),
        }
    }
    Ok(target)
}

fn extension_of(path: &str) -> Option<String> {
    Path::new(path)
        .extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
}

fn interpreter_for(entry_point: &str) -> Result<(String, &'static str), ToolError> {
    let extension = extension_of(entry_point).ok_or(ToolError::InvalidEntryPoint {
        reason: "no extension",
    })?;
    ALLOWED_EXTENSIONS
        .iter()
        .find(|(allowed, _)| *allowed == extension)
        .map(|(_, interpreter)| (extension, *interpreter))
        .ok_or(ToolError::InvalidEntryPoint {
            reason: "disallowed extension",
        })
}

fn relative_path(root: &Path, path: &Path) -> Result<String, ToolError> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| ToolError::UnrepresentablePath)?;
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                parts.push(part.to_str().ok_or(ToolError::UnrepresentablePath)?)
            }
            _ => return Err(ToolError::UnrepresentablePath),
        }
    }
    Ok(parts.join("/"))
}

fn disallowed(relative: &str) -> ToolError {
    ToolError::DisallowedFileType {
        relative_path: relative.to_string(),
    }
}

/// Checks that every file below `directory` has an allowed extension.
///
/// Symlinks, files without an extension and any other extension are rejected.
pub fn check_file_types(directory: &Path) -> Result<(), ToolError> {
    for (relative, _) in walk(directory)? {
        let allowed = extension_of(&relative).is_some_and(|extension| {
            ALLOWED_EXTENSIONS
                .iter()
                .any(|(allowed, _)| *allowed == extension)
        });
        if !allowed {
            return Err(disallowed(&relative));
        }
    }
    Ok(())
}

/// Checks that `entry_point` is an existing allow-listed file inside `directory`.
pub fn check_entry_point(directory: &Path, entry_point: &str) -> Result<PathBuf, ToolError> {
    if entry_point.is_empty() {
        return Err(ToolError::InvalidEntryPoint { reason: "empty" });
    }
    let mut path = directory.to_path_buf();
    for component in Path::new(entry_point).components() {
        match component {
            Component::Normal(part) if part.to_string_lossy().contains(':') => {
                return Err(ToolError::InvalidEntryPoint {
                    reason: "contains a ':' component",
                });
            }
            Component::Normal(part) => path.push(part),
            _ => {
                return Err(ToolError::InvalidEntryPoint {
                    reason: "escapes the tool directory",
                });
            }
        }
    }
    interpreter_for(entry_point)?;
    let metadata = fs::symlink_metadata(&path)
        .map_err(|_| ToolError::InvalidEntryPoint { reason: "missing" })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ToolError::InvalidEntryPoint {
            reason: "not a regular file",
        });
    }
    Ok(path)
}

fn file_sha256(path: &Path) -> io::Result<String> {
    let content = fs::read(path)?;
    let digest = Sha256::digest(&content);
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Canonical digest of a directory: sorted relative paths plus each file's content SHA-256.
pub fn digest_directory(directory: &Path) -> Result<String, ToolError> {
    let files = walk(directory)?;
    let mut members = Vec::with_capacity(files.len());
    for (relative, path) in files {
        let content = file_sha256(&path).map_err(|_| ToolError::Io {
            operation: "hash tool file",
        })?;
        members.push(serde_json::json!({"path": relative, "sha256": content}));
    }
    Ok(canonical_sha256(&serde_json::Value::Array(members)))
}

fn load_registry(registry_path: &Path) -> Result<BTreeMap<String, RegistryEntry>, ToolError> {
    let content = match fs::read(registry_path) {
        Ok(content) => content,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(_) => {
            return Err(ToolError::Io {
                operation: "read tool registry",
            });
        }
    };
    let entries: Vec<RegistryEntry> =
        serde_json::from_slice(&content).map_err(|_| ToolError::CorruptRegistry)?;
    let mut map = BTreeMap::new();
    for entry in entries {
        if map.insert(entry.request_id.clone(), entry).is_some() {
            return Err(ToolError::CorruptRegistry);
        }
    }
    Ok(map)
}

/// Writes the registry through `<registry>.tmp` and rename; on failure removes the temp file.
fn write_registry(
    registry_path: &Path,
    entries: &BTreeMap<String, RegistryEntry>,
) -> Result<(), ToolError> {
    let ordered: Vec<&RegistryEntry> = entries.values().collect();
    let mut body =
        canonical_json(&serde_json::to_value(&ordered).map_err(|_| ToolError::CorruptRegistry)?);
    body.push('\n');
    let mut temp_name = registry_path.as_os_str().to_owned();
    temp_name.push(TEMP_SUFFIX);
    let temp_path = PathBuf::from(temp_name);
    let io_error = |operation: &'static str| ToolError::Io { operation };
    if let Some(parent) = registry_path.parent() {
        fs::create_dir_all(parent).map_err(|_| io_error("create registry directory"))?;
    }
    // A link at the temporary path is never followed: the write below would land on its
    // target. A plain leftover from an interrupted write is removed first.
    match fs::symlink_metadata(&temp_path) {
        Ok(metadata) if is_link(&metadata) => {
            return Err(io_error("temporary registry path is a link"));
        }
        Ok(_) => {
            fs::remove_file(&temp_path).map_err(|_| io_error("remove stale temporary registry"))?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err(io_error("inspect temporary registry path")),
    }
    let write = (|| -> io::Result<()> {
        use std::io::Write;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        file.write_all(body.as_bytes())?;
        fs::rename(&temp_path, registry_path)
    })();
    if write.is_err() {
        let _ = fs::remove_file(&temp_path);
        return Err(io_error("write tool registry"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Exercise the exact manifest conversion even on filesystems that reject raw bytes.
    #[cfg(unix)]
    #[test]
    fn manifest_rejects_unrepresentable_components_without_lossy_conversion() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let root = Path::new("tools");
        for bytes in [b"sub/\xff.py".as_slice(), b"\xff/run.py"] {
            let path = root.join(OsStr::from_bytes(bytes));
            assert!(matches!(
                relative_path(root, &path),
                Err(ToolError::UnrepresentablePath)
            ));
        }
    }

    #[cfg(windows)]
    #[test]
    fn manifest_rejects_unpaired_surrogates_without_lossy_conversion() {
        use std::os::windows::ffi::OsStringExt;
        let root = Path::new("tools");
        let name = std::ffi::OsString::from_wide(&[0xd800]);
        for path in [root.join(&name), root.join(&name).join("run.py")] {
            assert!(matches!(
                relative_path(root, &path),
                Err(ToolError::UnrepresentablePath)
            ));
        }
    }

    #[test]
    fn manifest_rejects_paths_outside_the_root_and_parent_components() {
        let root = Path::new("tools");
        assert_eq!(
            relative_path(root, &root.join("sub").join("café.py")).unwrap(),
            "sub/café.py"
        );
        for path in [
            Path::new("/run.py"),
            Path::new("other/run.py"),
            Path::new("tools/../run.py"),
            #[cfg(windows)]
            Path::new(r"C:\tools\run.py"),
        ] {
            assert!(matches!(
                relative_path(root, path),
                Err(ToolError::UnrepresentablePath)
            ));
        }
    }

    #[test]
    fn entry_point_traversal_and_absolute_paths_are_rejected() {
        let directory = Path::new("/nonexistent");
        for entry in ["../tool.py", "/tool.py", "a/../../tool.py", "", "tool.exe"] {
            assert!(
                check_entry_point(directory, entry).is_err(),
                "{entry} must be rejected"
            );
        }
    }

    #[test]
    fn interpreter_is_selected_by_extension() {
        assert_eq!(interpreter_for("run.py").unwrap().1, "/usr/bin/python3");
        assert_eq!(interpreter_for("nested/Run.SH").unwrap().1, "/bin/sh");
        assert_eq!(interpreter_for("run.js").unwrap().1, "/usr/bin/node");
        assert!(interpreter_for("run").is_err());
        assert!(interpreter_for("run.rs").is_err());
    }

    #[test]
    fn limits_produce_a_network_less_sandbox_config() {
        let limits = ToolLimits::new(1.5, 1024, 32, 500);
        let config = limits
            .sandbox_config(Path::new("/data/tools/a"), "run.py")
            .unwrap();
        assert!(!config.allow_network);
        assert_eq!(config.cpu_count, 1.5);
        assert_eq!(config.memory_bytes, 1024);
        assert_eq!(config.process_limit, 32);
        assert_eq!(config.command, ["/usr/bin/python3", "/workspace/run.py"]);
        assert_eq!(config.workspace, "/data/tools/a");
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_entry_point_is_rejected() {
        let directory = std::env::temp_dir().join("octog-tool-symlink-test");
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("real.py"), "print(1)").unwrap();
        std::os::unix::fs::symlink(directory.join("real.py"), directory.join("link.py")).unwrap();
        assert!(check_entry_point(&directory, "link.py").is_err());
        assert!(check_file_types(&directory).is_err());
        let _ = fs::remove_dir_all(&directory);
    }
}

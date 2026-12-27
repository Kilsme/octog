// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Port traits (`ProcessRunner` / `Prober` / `GitCheckout` / `AnchorStore` / `Clock`), the values
//! they exchange and the configuration error (RFC 0269 §4b, §9).
//!
//! Nothing here names an infrastructure crate: the traits return boxed futures built from `std`
//! so the executor in `bootstrap/` drives any implementation, real or scripted, the same way.
//! The values the Ports exchange — the `/healthz` report, the anchor and the configuration
//! error — live here too (RFC 0269 §11); `domain` builds its decisions on top of them.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// An owned, boxed future; the Port methods are object-safe without an extra crate.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// How a Port failed to answer; the variants carry no path, URL, stderr or environment value
/// (RFC 0269 §9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PortError {
    /// Nothing listens on the address (connection refused).
    #[error("connection refused")]
    Refused,
    /// The request or the wait exceeded its bound.
    #[error("timed out")]
    TimedOut,
    /// The peer answered something that could not be used, or any other I/O failure.
    #[error("transport error")]
    Transport,
    /// The file or directory does not exist.
    #[error("not found")]
    NotFound,
    /// Any other failure of the underlying operation.
    #[error("io error")]
    Io,
}

/// Everything the process Port needs to start one program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnRequest {
    /// Program to start, resolved through `PATH` when it is a bare name.
    pub program: String,
    /// Command-line arguments.
    pub args: Vec<String>,
    /// The complete environment of the new process: it starts with `env_clear()` and receives
    /// exactly these pairs (RFC 0269 §1, §4b, §7).
    pub env: Vec<(String, String)>,
    /// Working directory; `None` inherits the Supervisor's.
    pub current_dir: Option<PathBuf>,
}

/// A started process the Supervisor owns until it is detached or killed.
pub trait Child: Send {
    /// Process id.
    fn id(&self) -> u32;

    /// Resolves with the exit code once the process ends. A process ended by a signal has no
    /// code and reports `1`, the "other error" code of RFC 0269 §4a.
    fn wait(&mut self) -> BoxFuture<'_, Result<u8, PortError>>;

    /// Terminates the whole process tree and waits for the direct child to be gone, within
    /// `bound`; `Err(TimedOut)` when the child outlives the bound.
    fn kill_tree(&mut self, bound: Duration) -> BoxFuture<'_, Result<(), PortError>>;

    /// Releases the process: it keeps running and is no longer tracked. Only a healthy child is
    /// detached; every other path goes through [`Self::kill_tree`].
    fn detach(self: Box<Self>);
}

/// Starts processes with an empty environment and an explicit allow-list.
pub trait ProcessRunner: Send + Sync {
    /// Starts one process; `Err(NotFound)` / `Err(PermissionDenied)` / `Err(Io)` when it cannot.
    fn spawn(&self, request: &SpawnRequest) -> Result<Box<dyn Child>, PortError>;
}

/// The JSON body of `/healthz` (RFC 0269 §1); all four fields are required strings. Extra
/// fields are ignored: §2 requires these four to exist, not that nothing else does.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct HealthBody {
    /// `"ok"` for a healthy process.
    pub status: String,
    /// Version string of the running binary.
    pub version: String,
    /// Build commit, 40-hex or `unknown`.
    pub commit: String,
    /// Boot identity of the running process.
    pub boot_id: String,
}

/// One `/healthz` answer: the HTTP status and the body when it parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthReport {
    /// HTTP status code as observed; redirects are not followed (§3).
    pub http_status: u16,
    /// Parsed body, `None` when the body was not valid §1 JSON.
    pub body: Option<HealthBody>,
}

impl HealthReport {
    /// Builds a report.
    pub fn new(http_status: u16, body: Option<HealthBody>) -> Self {
        Self { http_status, body }
    }

    /// `true` for any `3xx` (§3).
    pub fn is_redirect(&self) -> bool {
        (300..400).contains(&self.http_status)
    }
}

/// Bounded `GET /healthz` with redirects rejected.
pub trait Prober: Send + Sync {
    /// One request to `url` (owned so the future may outlive the caller's borrow) with a per-request
    /// timeout. A `3xx` answer is returned as a report without a body and never followed.
    fn health(
        &self,
        url: String,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<HealthReport, PortError>>;
}

/// Classification of `git status --porcelain --ignored --untracked-files=all` (RFC 0269 E4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorktreeStatus {
    /// No tracked or untracked change.
    pub clean: bool,
    /// Every ignored entry lies under `target/`.
    pub ignored_ok: bool,
}

/// Read-only access to the managed checkout plus the one permitted write.
pub trait GitCheckout: Send + Sync {
    /// `git rev-parse HEAD`, 40 hex characters.
    fn head(&self) -> Result<String, PortError>;
    /// `git rev-parse HEAD^`; `Ok(None)` when `HEAD` has no parent.
    fn first_parent(&self) -> Result<Option<String>, PortError>;
    /// E4 classification of the worktree.
    fn status(&self) -> Result<WorktreeStatus, PortError>;
    /// `git rev-parse --show-toplevel` of the checkout.
    fn toplevel(&self) -> Result<PathBuf, PortError>;
    /// The only write: `git reset --hard <commit>` inside the checkout.
    fn reset_hard(&self, commit: &str) -> Result<(), PortError>;
}

/// The stable anchor `<data_dir>/supervisor/stable.json` (RFC 0269 §5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StableAnchor {
    /// The commit proven healthy.
    pub commit: String,
    /// The candidate commit whose first parent is `commit`; must equal the checkout `HEAD`.
    pub first_parent: String,
    /// When the anchor was written, epoch milliseconds.
    pub recorded_at_millis: u64,
}

/// Read/write access to the anchor file (RFC 0269 §5).
pub trait AnchorStore: Send + Sync {
    /// Reads the file; `Ok(None)` when it does not exist.
    fn read(&self) -> Result<Option<String>, PortError>;
    /// Writes the canonical JSON atomically (temporary file, `sync_all`, rename).
    fn write(&self, anchor: &StableAnchor) -> Result<(), PortError>;
}

/// Time source and sleeping, injected so the budget logic is testable.
pub trait Clock: Send + Sync {
    /// Epoch milliseconds.
    fn now_millis(&self) -> u64;
    /// Resolves after `millis`.
    fn sleep(&self, millis: u64) -> BoxFuture<'static, ()>;
}

/// Error of `supervisor` configuration parsing; carries key names and static reasons only,
/// never a configured value (RFC 0269 §9).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// The key is not part of the §4b table.
    #[error("unknown key `{key}`")]
    UnknownKey {
        /// The offending key.
        key: String,
    },
    /// A required key is absent.
    #[error("missing required key `{key}`")]
    MissingKey {
        /// The missing key.
        key: String,
    },
    /// The value of a key is invalid; `reason` never echoes the value.
    #[error("key `{key}`: {reason}`")]
    Invalid {
        /// The offending key.
        key: String,
        /// Static description of what is wrong.
        reason: &'static str,
    },
    /// The name starts with the Supervisor's internal prefix.
    #[error("key `child_env`: name `{name}` is reserved for the Supervisor")]
    ForbiddenEnvName {
        /// The forbidden variable name.
        name: String,
    },
    /// A variable named by `OCTOG_*_API_KEY_ENV` is not in `child_env`.
    #[error("key `{key}`: names the variable `{name}`, which is not in `child_env`")]
    NamedKeyNotListed {
        /// The key that named it.
        key: String,
        /// The variable name it points to (a name, never a value).
        name: String,
    },
}

impl ConfigError {
    /// The variant's name, for logs: it never contains a key, a section or a value.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::UnknownKey { .. } => "UnknownKey",
            Self::MissingKey { .. } => "MissingKey",
            Self::Invalid { .. } => "Invalid",
            Self::ForbiddenEnvName { .. } => "ForbiddenEnvName",
            Self::NamedKeyNotListed { .. } => "NamedKeyNotListed",
        }
    }
}

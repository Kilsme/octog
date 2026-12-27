// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Directory signal source (RFC 0229 §2, A2, A3, A6, A10).
//!
//! # Confinement
//!
//! The configured root is canonicalised by resolving its **ancestors** only; the final
//! component is kept and rejected when it is a symlink. The root is then opened once with
//! `O_NOFOLLOW | O_DIRECTORY` and that handle anchors every later operation: sub-directories
//! and files are opened **relative to a directory handle**, never by absolute path.
//!
//! Every entry is type-checked with `statat(AT_SYMLINK_NOFOLLOW)` and only regular files are
//! opened, with `openat(O_NOFOLLOW | O_NONBLOCK)`. The opened handle must still be a regular
//! file with the same device and inode as the metadata check; otherwise it is closed and
//! counted as `skipped_special`. A symlink swapped in after the check fails at `openat`
//! (`ELOOP`), a different regular file fails the identity comparison, and `O_NONBLOCK`
//! prevents a FIFO swapped in between the checks from blocking the open.
//!
//! # Blocking IO
//!
//! Scanning is synchronous file IO. [`DirectorySource::scan`] is the blocking entry point and
//! the caller owns the blocking task: the watcher runs it in `spawn_blocking` so it can await
//! the `JoinHandle` after cancellation (RFC 0229 §4). `SignalSourcePort::poll` is a convenience
//! wrapper for callers that do not need that handle.

use crate::contracts::signals::SignalSourceError;

/// Default per-poll file budget (RFC 0229 §2).
pub const DEFAULT_MAX_FILES_PER_POLL: usize = 10_000;
/// Default per-file size cap in bytes.
pub const DEFAULT_MAX_FILE_BYTES: u64 = 1_048_576;
/// Default per-poll total byte budget.
pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 67_108_864;
/// Default per-poll directory entry limit.
pub const DEFAULT_MAX_DIR_ENTRIES_PER_POLL: usize = 100_000;
/// Default traversal depth limit.
pub const DEFAULT_MAX_DEPTH: usize = 16;
/// Largest accepted `max_depth` (RFC 0229 A7a).
pub const MAX_DEPTH_LIMIT: usize = 64;

/// Limits of one directory source; every value must be positive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryLimits {
    /// Files successfully hashed per poll, including empty files (RFC 0229 §2).
    /// Skips count toward the enumeration limit and any bytes read still count
    /// toward the total byte limit.
    pub max_files_per_poll: usize,
    /// Per-file size cap; larger files are skipped and counted.
    pub max_file_bytes: u64,
    /// Total bytes read per poll.
    pub max_total_bytes: u64,
    /// Directory entries enumerated per poll; beyond it the poll is `TooLarge`.
    pub max_dir_entries_per_poll: usize,
    /// Traversal depth; beyond it the poll is `TooLarge`.
    pub max_depth: usize,
}

impl Default for DirectoryLimits {
    fn default() -> Self {
        Self {
            max_files_per_poll: DEFAULT_MAX_FILES_PER_POLL,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            max_dir_entries_per_poll: DEFAULT_MAX_DIR_ENTRIES_PER_POLL,
            max_depth: DEFAULT_MAX_DEPTH,
        }
    }
}

impl DirectoryLimits {
    fn validate(&self) -> Result<(), SignalSourceError> {
        let positive = [
            ("max_files_per_poll", self.max_files_per_poll as u64),
            ("max_file_bytes", self.max_file_bytes),
            ("max_total_bytes", self.max_total_bytes),
            (
                "max_dir_entries_per_poll",
                self.max_dir_entries_per_poll as u64,
            ),
            ("max_depth", self.max_depth as u64),
        ];
        for (field, value) in positive {
            if value == 0 {
                return Err(SignalSourceError::InvalidConfig {
                    field,
                    reason: "must be a positive integer".to_string(),
                });
            }
        }
        if self.max_depth > MAX_DEPTH_LIMIT {
            return Err(SignalSourceError::InvalidConfig {
                field: "max_depth",
                reason: format!("must be within 1..={MAX_DEPTH_LIMIT}"),
            });
        }
        Ok(())
    }
}

/// Counters of the most recent successful scan, excluding names and contents.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanCounters {
    /// Regular files read and hashed.
    pub files_read: usize,
    /// Entries skipped because the name is not UTF-8 (A2); no lossy conversion happens.
    pub skipped_non_utf8_name: usize,
    /// Entries skipped because they are not regular files, fail the no-follow open or lose
    /// the identity comparison.
    pub skipped_special: usize,
    /// Regular files above `max_file_bytes`; they yield no signal.
    pub skipped_too_large: usize,
}

// Only the native adapters enumerate candidates. Unsupported targets fail at construction.
#[cfg(any(unix, windows))]
mod scan;

#[cfg(unix)]
mod unix;

#[cfg(unix)]
pub use unix::{DirectorySource, DirectorySourceConfig};

#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub use windows::{DirectorySource, DirectorySourceConfig};

#[cfg(not(any(unix, windows)))]
mod unsupported;

#[cfg(not(any(unix, windows)))]
pub use unsupported::{DirectorySource, DirectorySourceConfig};

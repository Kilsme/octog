// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Unix directory source (Linux and macOS, RFC 0229 A2).

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use rustix::fs::{AtFlags, Dev, Dir, FileType, Mode, OFlags, Stat};
use sha2::{Digest, Sha256};

use async_trait::async_trait;

use super::scan::{ReadOutcome, scan_candidates, with_poll_counters};
use super::{DirectoryLimits, ScanCounters};
use crate::contracts::signals::{
    BlockingSignalSourcePort, SignalSourceCounters, SignalSourceError, SignalSourceId,
    SignalSourcePort, SourceCursor, SourcePoll,
};

/// A directory signal source; construction opens and validates the root.
pub struct DirectorySource {
    inner: Arc<Inner>,
}

struct Inner {
    source_id: SignalSourceId,
    root: String,
    limits: DirectoryLimits,
    anchor: OwnedFd,
    counters: Mutex<ScanCounters>,
}

impl std::fmt::Debug for DirectorySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The canonical root may be sensitive; only the identifier and counters are printable.
        f.debug_struct("DirectorySource")
            .field("id", &self.inner.source_id)
            .field("limits", &self.inner.limits)
            .finish_non_exhaustive()
    }
}

impl DirectorySource {
    /// The validated source identifier.
    pub fn source_id(&self) -> &SignalSourceId {
        &self.inner.source_id
    }

    /// The canonical root text persisted in `signal_source_state.root` (A6).
    pub fn root(&self) -> &str {
        &self.inner.root
    }

    /// The configured limits.
    pub fn limits(&self) -> &DirectoryLimits {
        &self.inner.limits
    }

    /// Counters of the last successful poll, preserved across cancellation and errors.
    pub fn counters(&self) -> ScanCounters {
        *self.inner.counters.lock().unwrap()
    }
}

#[async_trait]
impl SignalSourcePort for DirectorySource {
    /// Convenience wrapper over [`Self::scan`]; the watcher uses `scan` directly so it owns
    /// the blocking task's `JoinHandle` (RFC 0229 §4).
    async fn poll(&self, cursor: Option<&SourceCursor>) -> Result<SourcePoll, SignalSourceError> {
        let source = self.clone();
        let cursor = cursor.cloned();
        tokio::task::spawn_blocking(move || source.scan(cursor.as_ref()))
            .await
            .map_err(|_| SignalSourceError::Cancelled)?
    }

    fn counters(&self) -> SignalSourceCounters {
        directory_counters(self.counters())
    }
}

impl BlockingSignalSourcePort for DirectorySource {
    fn poll_blocking(
        &self,
        cursor: Option<&SourceCursor>,
        is_cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<SourcePoll, SignalSourceError> {
        self.scan_with_cancellation(cursor, is_cancelled)
    }

    fn counters(&self) -> SignalSourceCounters {
        directory_counters(self.counters())
    }
}

fn directory_counters(counters: ScanCounters) -> SignalSourceCounters {
    SignalSourceCounters {
        files_read: counters.files_read as u64,
        skipped_non_utf8_name: counters.skipped_non_utf8_name as u64,
        skipped_special: counters.skipped_special as u64,
        skipped_too_large: counters.skipped_too_large as u64,
        skipped_no_identity: 0,
    }
}

/// Configuration of one directory source.
pub struct DirectorySourceConfig {
    source_id: SignalSourceId,
    root: PathBuf,
    limits: DirectoryLimits,
    anchor: OwnedFd,
}

impl std::fmt::Debug for DirectorySourceConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The root may be sensitive; only the validated identifier is printable.
        f.debug_struct("DirectorySourceConfig")
            .field("id", &self.source_id)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

fn invalid(field: &'static str, reason: &str) -> SignalSourceError {
    SignalSourceError::InvalidConfig {
        field,
        reason: reason.to_string(),
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::Normal(_) => normalized.push(component),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Prefix(_) => unreachable!("Unix paths have no prefix"),
        }
    }
    normalized
}

impl DirectorySourceConfig {
    /// Validates the configuration and opens the root (RFC 0229 §2, A6).
    ///
    /// `root` must be absolute. Its ancestors are resolved (`std::fs::canonicalize`), the final
    /// component is kept and rejected when it is a symlink, and the result is opened once with
    /// `O_NOFOLLOW | O_DIRECTORY`; the handle anchors every later read. Failures name `root`
    /// or a limit field, never the path.
    pub fn new(
        source_id: &str,
        root: &str,
        limits: DirectoryLimits,
    ) -> Result<Self, SignalSourceError> {
        let source_id = SignalSourceId::new(source_id)?;
        limits.validate()?;
        let root = PathBuf::from(root);
        if !root.is_absolute() {
            return Err(invalid("root", "must be an absolute path"));
        }
        let root = lexical_normalize(&root);
        // Ancestors are resolved; the final component is kept for the no-follow open.
        let canonical = match (root.parent(), root.file_name()) {
            (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
                let parent = std::fs::canonicalize(parent)
                    .map_err(|_| invalid("root", "ancestors cannot be resolved"))?;
                parent.join(name)
            }
            _ => root.clone(),
        };
        let metadata = rustix::fs::statat(rustix::fs::CWD, &canonical, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|_| invalid("root", "cannot be inspected"))?;
        if FileType::from_raw_mode(metadata.st_mode) == FileType::Symlink {
            return Err(invalid("root", "final component must not be a symlink"));
        }
        if canonical.to_str().is_none() {
            return Err(invalid("root", "must be valid UTF-8"));
        }
        let anchor = rustix::fs::open(
            &canonical,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| invalid("root", "cannot be opened without following symlinks"))?;
        verify_identity(&anchor, metadata.st_dev, metadata.st_ino)
            .map_err(|_| invalid("root", "changed during validation"))?;
        Ok(Self {
            source_id,
            root: canonical,
            limits,
            anchor,
        })
    }

    /// Builds the source from the root handle pinned during validation.
    pub fn build(self) -> Result<DirectorySource, SignalSourceError> {
        let root = self.root.to_str().unwrap_or_default().to_string();
        Ok(DirectorySource {
            inner: Arc::new(Inner {
                source_id: self.source_id,
                root,
                limits: self.limits,
                anchor: self.anchor,
                counters: Mutex::new(ScanCounters::default()),
            }),
        })
    }
}

impl Clone for DirectorySource {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

/// One regular-file candidate collected during enumeration.
struct Candidate {
    rel_path: String,
    parent: String,
    name: CString,
    dev: Dev,
    ino: u64,
    len: u64,
}

#[derive(Clone, Copy)]
struct DirectoryIdentity {
    dev: Dev,
    ino: u64,
}

impl AsRef<str> for Candidate {
    fn as_ref(&self) -> &str {
        &self.rel_path
    }
}

impl DirectorySource {
    /// Blocking scan entry point; the caller owns the blocking task (RFC 0229 §4).
    ///
    /// Both platforms use `scan_candidates` for continuation. `with_poll_counters`
    /// publishes counters only after the entire poll succeeds.
    ///
    /// Returns `Changed { budget_exhausted: true, .. }` with `resume_after` set to the last
    /// processed relative path when a read budget runs out; the next poll continues after that
    /// point, and the poll after a finished continuation is a full scan again. Enumeration
    /// beyond `max_dir_entries_per_poll` or `max_depth` is `TooLarge` and commits nothing.
    ///
    /// A skipped file advances the checkpoint without adding a manifest entry. A full
    /// scan considers it again. Inspect skip counters for files that repeatedly fail.
    pub fn scan(&self, cursor: Option<&SourceCursor>) -> Result<SourcePoll, SignalSourceError> {
        self.scan_with_cancellation(cursor, &|| false)
    }

    fn scan_with_cancellation(
        &self,
        cursor: Option<&SourceCursor>,
        is_cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<SourcePoll, SignalSourceError> {
        with_poll_counters(&self.inner.counters, |counters| {
            let mut candidates = Vec::new();
            let mut directories = HashMap::new();
            self.enumerate_with_cancellation(
                &mut candidates,
                &mut directories,
                counters,
                is_cancelled,
            )?;
            let mut parents = ParentCache::default();
            scan_candidates(
                &self.inner.source_id,
                &self.inner.limits,
                cursor,
                counters,
                &mut candidates,
                is_cancelled,
                |candidate, counters, allowance| {
                    self.read_candidate(candidate, &directories, &mut parents, counters, allowance)
                },
            )
        })
    }

    /// Walks the whole tree from the anchor with handle-relative, no-follow opens.
    #[cfg(test)]
    fn enumerate(
        &self,
        candidates: &mut Vec<Candidate>,
        directories: &mut HashMap<String, DirectoryIdentity>,
        counters: &mut ScanCounters,
    ) -> Result<(), SignalSourceError> {
        self.enumerate_with_cancellation(candidates, directories, counters, &|| false)
    }

    fn enumerate_with_cancellation(
        &self,
        candidates: &mut Vec<Candidate>,
        directories: &mut HashMap<String, DirectoryIdentity>,
        counters: &mut ScanCounters,
        is_cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<(), SignalSourceError> {
        let root_stat =
            rustix::fs::fstat(&self.inner.anchor).map_err(|_| SignalSourceError::Transport {
                reason: "root handle cannot be inspected".to_string(),
            })?;
        directories.insert(
            String::new(),
            DirectoryIdentity {
                dev: root_stat.st_dev,
                ino: root_stat.st_ino,
            },
        );
        // `Dir::read_from` opens an independent descriptor of "." relative to this one, so
        // consecutive polls never share a directory-stream offset.
        let root = duplicate(&self.inner.anchor).map_err(|_| SignalSourceError::Transport {
            reason: "root handle cannot be duplicated".to_string(),
        })?;
        let mut entries_seen = 0usize;
        self.enumerate_directory(
            String::new(),
            root,
            0,
            &mut entries_seen,
            candidates,
            directories,
            counters,
            is_cancelled,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn enumerate_directory(
        &self,
        prefix: String,
        directory: OwnedFd,
        depth: usize,
        entries_seen: &mut usize,
        candidates: &mut Vec<Candidate>,
        directories: &mut HashMap<String, DirectoryIdentity>,
        counters: &mut ScanCounters,
        is_cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<(), SignalSourceError> {
        let mut listing = Dir::read_from(&directory).map_err(|_| SignalSourceError::Transport {
            reason: "directory listing failed".to_string(),
        })?;
        for entry in listing.by_ref() {
            if is_cancelled() {
                return Err(SignalSourceError::Cancelled);
            }
            let entry = entry.map_err(|_| SignalSourceError::Transport {
                reason: "directory listing failed".to_string(),
            })?;
            let name = entry.file_name();
            if name.to_bytes() == b"." || name.to_bytes() == b".." {
                continue;
            }
            *entries_seen += 1;
            if *entries_seen > self.inner.limits.max_dir_entries_per_poll {
                return Err(SignalSourceError::TooLarge {
                    reason: "directory entries exceed max_dir_entries_per_poll".to_string(),
                });
            }
            let Some(name_text) = entry_name(name, counters) else {
                continue;
            };
            let rel_path = if prefix.is_empty() {
                name_text.to_string()
            } else {
                format!("{prefix}/{name_text}")
            };
            let stat = match rustix::fs::statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(error) if expected_errno(error) => {
                    counters.skipped_special += 1;
                    continue;
                }
                Err(_) => {
                    return Err(SignalSourceError::Transport {
                        reason: "directory entry metadata cannot be read".to_string(),
                    });
                }
            };
            match FileType::from_raw_mode(stat.st_mode) {
                FileType::RegularFile => candidates.push(Candidate {
                    rel_path,
                    parent: prefix.clone(),
                    name: name.to_owned(),
                    dev: stat.st_dev,
                    ino: stat.st_ino,
                    len: stat.st_size.max(0) as u64,
                }),
                FileType::Directory => {
                    if depth + 1 > self.inner.limits.max_depth {
                        return Err(SignalSourceError::TooLarge {
                            reason: "directory depth exceeds max_depth".to_string(),
                        });
                    }
                    match open_child(&directory, name, OFlags::DIRECTORY).and_then(|child| {
                        verify_identity(&child, stat.st_dev, stat.st_ino)?;
                        Ok(child)
                    }) {
                        Ok(child) => {
                            directories.insert(
                                rel_path.clone(),
                                DirectoryIdentity {
                                    dev: stat.st_dev,
                                    ino: stat.st_ino,
                                },
                            );
                            self.enumerate_directory(
                                rel_path,
                                child,
                                depth + 1,
                                entries_seen,
                                candidates,
                                directories,
                                counters,
                                is_cancelled,
                            )?;
                        }
                        Err(error) if expected_entry_race(&error) => {
                            counters.skipped_special += 1;
                        }
                        Err(_) => {
                            return Err(SignalSourceError::Transport {
                                reason: "subdirectory cannot be opened reliably".to_string(),
                            });
                        }
                    }
                }
                // Symlinks, sockets, FIFOs and devices are never opened.
                _ => counters.skipped_special += 1,
            }
        }
        Ok(())
    }

    /// Opens one candidate relative to its parent handle and reads it when the identity holds.
    ///
    /// `allowance` is the smaller of the per-file cap and the remaining per-poll byte budget;
    /// every read is bounded by it, so neither budget is ever exceeded, not even by one buffer
    /// when the file grows after the metadata check.
    fn read_candidate(
        &self,
        candidate: &Candidate,
        directories: &HashMap<String, DirectoryIdentity>,
        parents: &mut ParentCache,
        counters: &mut ScanCounters,
        allowance: u64,
    ) -> ReadOutcome {
        let file_cap = self.inner.limits.file_cap();
        if candidate.len > file_cap {
            counters.skipped_too_large += 1;
            return ReadOutcome::Skipped { bytes: 0 };
        }
        if candidate.len > allowance {
            return ReadOutcome::Budget;
        }
        let parent = match parents.open(&self.inner.anchor, &candidate.parent, directories) {
            Ok(parent) => parent,
            Err(error) if expected_entry_race(&error) => {
                counters.skipped_special += 1;
                return ReadOutcome::Skipped { bytes: 0 };
            }
            Err(_) => return ReadOutcome::Failed,
        };
        let file = match open_child(&parent, &candidate.name, OFlags::NONBLOCK) {
            Ok(file) => file,
            Err(error) if expected_entry_race(&error) => {
                counters.skipped_special += 1;
                return ReadOutcome::Skipped { bytes: 0 };
            }
            Err(_) => return ReadOutcome::Failed,
        };
        let stat = match rustix::fs::fstat(&file) {
            Ok(stat) => stat,
            Err(_) => return ReadOutcome::Failed,
        };
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
            || stat.st_dev != candidate.dev
            || stat.st_ino != candidate.ino
        {
            counters.skipped_special += 1;
            return ReadOutcome::Skipped { bytes: 0 };
        }
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            // Never read beyond either budget. The final metadata check detects growth without
            // consuming a probe byte that the poll cannot account for.
            let remaining = allowance - total;
            let want = usize::try_from(remaining)
                .unwrap_or(usize::MAX)
                .min(buffer.len());
            if want == 0 {
                break;
            }
            match rustix::io::read(&file, &mut buffer[..want]) {
                Ok(0) => break,
                Ok(count) => {
                    total += count as u64;
                    hasher.update(&buffer[..count]);
                }
                Err(rustix::io::Errno::INTR) => continue,
                Err(_) => return ReadOutcome::Failed,
            }
        }
        let final_stat = match rustix::fs::fstat(&file) {
            Ok(stat) => stat,
            Err(_) => return ReadOutcome::Failed,
        };
        let final_len = final_stat.st_size.max(0) as u64;
        if final_stat.st_dev != candidate.dev || final_stat.st_ino != candidate.ino {
            counters.skipped_special += 1;
            return ReadOutcome::Skipped { bytes: total };
        }
        if final_stat.st_size != stat.st_size
            || final_stat.st_mtime != stat.st_mtime
            || final_stat.st_mtime_nsec != stat.st_mtime_nsec
        {
            return ReadOutcome::Failed;
        }
        if final_len > allowance {
            if allowance < file_cap {
                return ReadOutcome::Budget;
            }
            counters.skipped_too_large += 1;
            return ReadOutcome::Skipped { bytes: total };
        }
        if final_len != total {
            return ReadOutcome::Failed;
        }
        ReadOutcome::Hashed {
            digest: hasher.finalize().into(),
            bytes: total,
            mtime_millis: stat_millis(&final_stat),
        }
    }
}

/// Re-opens the parent chain from the anchor, caching the most recent chain.
#[derive(Default)]
struct ParentCache {
    prefix: Option<String>,
    chain: Vec<OwnedFd>,
}

impl ParentCache {
    fn open(
        &mut self,
        anchor: &OwnedFd,
        parent: &str,
        directories: &HashMap<String, DirectoryIdentity>,
    ) -> std::io::Result<OwnedFd> {
        if self.prefix.as_deref() != Some(parent) {
            let mut chain = Vec::new();
            let mut current = duplicate(anchor)?;
            if !parent.is_empty() {
                let mut prefix = String::new();
                for component in parent.split('/') {
                    let name = CString::new(component)
                        .map_err(|_| std::io::Error::other("invalid component"))?;
                    current = open_child(&current, &name, OFlags::DIRECTORY)?;
                    if !prefix.is_empty() {
                        prefix.push('/');
                    }
                    prefix.push_str(component);
                    let expected = directories
                        .get(&prefix)
                        .ok_or_else(|| std::io::Error::other("unknown parent directory"))?;
                    verify_identity(&current, expected.dev, expected.ino)?;
                    chain.push(duplicate(&current)?);
                }
            } else {
                chain.push(duplicate(&current)?);
            }
            self.prefix = Some(parent.to_string());
            self.chain = chain;
        }
        duplicate(
            self.chain
                .last()
                .ok_or_else(|| std::io::Error::other("empty chain"))?,
        )
    }
}

fn duplicate(fd: &OwnedFd) -> std::io::Result<OwnedFd> {
    Ok(rustix::io::fcntl_dupfd_cloexec(fd, 0)?)
}

fn open_child(directory: impl AsFd, name: &CStr, extra: OFlags) -> std::io::Result<OwnedFd> {
    Ok(rustix::fs::openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | extra,
        Mode::empty(),
    )?)
}

fn expected_entry_race(error: &std::io::Error) -> bool {
    let errno = error
        .raw_os_error()
        .map(rustix::io::Errno::from_raw_os_error);
    errno.is_some_and(expected_errno)
}

fn expected_errno(errno: rustix::io::Errno) -> bool {
    matches!(
        errno,
        rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP
    )
}

fn verify_identity(
    directory: impl AsFd,
    expected_dev: Dev,
    expected_ino: u64,
) -> std::io::Result<()> {
    let actual = rustix::fs::fstat(directory)?;
    if actual.st_dev != expected_dev || actual.st_ino != expected_ino {
        return Err(std::io::Error::from_raw_os_error(
            rustix::io::Errno::NOENT.raw_os_error(),
        ));
    }
    Ok(())
}

fn entry_name<'name>(name: &'name CStr, counters: &mut ScanCounters) -> Option<&'name str> {
    name.to_str()
        .inspect_err(|_| counters.skipped_non_utf8_name += 1)
        .ok()
}

fn stat_millis(stat: &Stat) -> i64 {
    let millis = i128::from(stat.st_mtime) * 1000 + i128::from(stat.st_mtime_nsec) / 1_000_000;
    millis.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

#[cfg(test)]
mod tests;

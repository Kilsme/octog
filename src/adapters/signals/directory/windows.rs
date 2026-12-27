// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Windows directory source (RFC 0229 A3 and A10).

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use async_trait::async_trait;
use cap_primitives::ambient_authority;
use cap_primitives::fs::{
    _WindowsByHandle, FollowSymlinks, Metadata, MetadataExt, OpenOptions, open, open_ambient_dir,
    open_dir_nofollow, read_base_dir, stat,
};
use sha2::{Digest, Sha256};

use super::scan::{ReadOutcome, scan_candidates, with_poll_counters};
use super::{DirectoryLimits, ScanCounters};
use crate::contracts::signals::{
    BlockingSignalSourcePort, SignalSourceCounters, SignalSourceError, SignalSourceId,
    SignalSourcePort, SourceCursor, SourcePoll,
};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

/// A directory signal source; construction opens and validates the root.
pub struct DirectorySource {
    inner: Arc<Inner>,
}

struct Inner {
    source_id: SignalSourceId,
    root: String,
    limits: DirectoryLimits,
    anchor: File,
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
    anchor: File,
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
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir | Component::Normal(_) => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
        }
    }
    normalized
}

impl DirectorySourceConfig {
    /// Validates the configuration and opens the root (RFC 0229 §2, A3 and A6).
    ///
    /// `root` must be absolute. Its ancestors are resolved, while the final component is
    /// inspected and opened without following reparse points. The resulting directory handle
    /// anchors every later operation. Failures name `root` or a limit field, never the path.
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
        if matches!(
            root.components().next(),
            Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _))
        ) {
            return Err(invalid("root", "UNC roots are not supported"));
        }
        let root = lexical_normalize(&root);
        let (canonical, anchor) = match (root.parent(), root.file_name()) {
            (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
                let parent = std::fs::canonicalize(parent)
                    .map_err(|_| invalid("root", "ancestors cannot be resolved"))?;
                let parent_anchor = open_ambient_dir(&parent, ambient_authority())
                    .map_err(|_| invalid("root", "ancestors cannot be opened"))?;
                let name = Path::new(name);
                let metadata = stat(&parent_anchor, name, FollowSymlinks::No)
                    .map_err(|_| invalid("root", "cannot be inspected"))?;
                if is_reparse_point(&metadata) {
                    return Err(invalid(
                        "root",
                        "final component must not be a reparse point",
                    ));
                }
                if !metadata.is_dir() {
                    return Err(invalid("root", "must be a directory"));
                }
                let expected = identity(&metadata)
                    .ok_or_else(|| invalid("root", "file identity is unavailable"))?;
                let anchor = open_dir_nofollow(&parent_anchor, name).map_err(|_| {
                    invalid("root", "cannot be opened without following reparse points")
                })?;
                let opened = Metadata::from_file(&anchor)
                    .map_err(|_| invalid("root", "cannot be inspected"))?;
                verify_directory(&opened, expected)
                    .map_err(|_| invalid("root", "changed during validation"))?;
                (parent.join(name), anchor)
            }
            _ => {
                let anchor = open_ambient_dir(&root, ambient_authority())
                    .map_err(|_| invalid("root", "cannot be opened as a directory"))?;
                let metadata = Metadata::from_file(&anchor)
                    .map_err(|_| invalid("root", "cannot be inspected"))?;
                if is_reparse_point(&metadata) || !metadata.is_dir() {
                    return Err(invalid("root", "must be a non-reparse directory"));
                }
                (root, anchor)
            }
        };
        if canonical.to_str().is_none() {
            return Err(invalid("root", "must be valid UTF-8"));
        }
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
    name: PathBuf,
    identity: FileIdentity,
    len: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    volume_serial_number: u32,
    file_index: u64,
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
        directories: &mut HashMap<String, FileIdentity>,
        counters: &mut ScanCounters,
    ) -> Result<(), SignalSourceError> {
        self.enumerate_with_cancellation(candidates, directories, counters, &|| false)
    }

    fn enumerate_with_cancellation(
        &self,
        candidates: &mut Vec<Candidate>,
        directories: &mut HashMap<String, FileIdentity>,
        counters: &mut ScanCounters,
        is_cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<(), SignalSourceError> {
        let root_metadata =
            Metadata::from_file(&self.inner.anchor).map_err(|_| SignalSourceError::Transport {
                reason: "root handle cannot be inspected".to_string(),
            })?;
        let root_identity =
            identity(&root_metadata).ok_or_else(|| SignalSourceError::Transport {
                reason: "root handle identity is unavailable".to_string(),
            })?;
        directories.insert(String::new(), root_identity);
        let root = self
            .inner
            .anchor
            .try_clone()
            .map_err(|_| SignalSourceError::Transport {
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
        directory: File,
        depth: usize,
        entries_seen: &mut usize,
        candidates: &mut Vec<Candidate>,
        directories: &mut HashMap<String, FileIdentity>,
        counters: &mut ScanCounters,
        is_cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<(), SignalSourceError> {
        let listing = read_base_dir(&directory).map_err(|_| SignalSourceError::Transport {
            reason: "directory listing failed".to_string(),
        })?;
        for entry in listing {
            if is_cancelled() {
                return Err(SignalSourceError::Cancelled);
            }
            let entry = entry.map_err(|_| SignalSourceError::Transport {
                reason: "directory listing failed".to_string(),
            })?;
            let name = entry.file_name();
            if name == "." || name == ".." {
                continue;
            }
            *entries_seen += 1;
            if *entries_seen > self.inner.limits.max_dir_entries_per_poll {
                return Err(SignalSourceError::TooLarge {
                    reason: "directory entries exceed max_dir_entries_per_poll".to_string(),
                });
            }
            let Some(name_text) = name.to_str() else {
                counters.skipped_non_utf8_name += 1;
                continue;
            };
            let rel_path = if prefix.is_empty() {
                name_text.to_string()
            } else {
                format!("{prefix}/{name_text}")
            };
            let name = PathBuf::from(name);
            let metadata = match stat(&directory, &name, FollowSymlinks::No) {
                Ok(metadata) => metadata,
                Err(error) if expected_entry_race(&error) => {
                    counters.skipped_special += 1;
                    continue;
                }
                Err(_) => {
                    return Err(SignalSourceError::Transport {
                        reason: "directory entry metadata cannot be read".to_string(),
                    });
                }
            };
            if is_reparse_point(&metadata) {
                counters.skipped_special += 1;
                continue;
            }
            if metadata.is_file() {
                let Some(file_identity) = identity(&metadata) else {
                    counters.skipped_special += 1;
                    continue;
                };
                candidates.push(Candidate {
                    rel_path,
                    parent: prefix.clone(),
                    name,
                    identity: file_identity,
                    len: metadata.len(),
                });
            } else if metadata.is_dir() {
                if depth + 1 > self.inner.limits.max_depth {
                    return Err(SignalSourceError::TooLarge {
                        reason: "directory depth exceeds max_depth".to_string(),
                    });
                }
                let expected = identity(&metadata).ok_or_else(|| SignalSourceError::Transport {
                    reason: "subdirectory identity is unavailable".to_string(),
                })?;
                match open_verified_directory(&directory, &name, expected) {
                    Ok(child) => {
                        directories.insert(rel_path.clone(), expected);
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
            } else {
                counters.skipped_special += 1;
            }
        }
        Ok(())
    }

    /// Opens one candidate relative to its parent handle and reads it when the identity holds.
    fn read_candidate(
        &self,
        candidate: &Candidate,
        directories: &HashMap<String, FileIdentity>,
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
        let file = match open_file(&parent, &candidate.name) {
            Ok(file) => file,
            Err(error) => {
                match current_entry_matches(&parent, &candidate.name, candidate.identity, false) {
                    Ok(false) => {
                        counters.skipped_special += 1;
                        return ReadOutcome::Skipped { bytes: 0 };
                    }
                    Err(current) if expected_entry_race(&current) => {
                        counters.skipped_special += 1;
                        return ReadOutcome::Skipped { bytes: 0 };
                    }
                    _ if expected_entry_race(&error) => {
                        counters.skipped_special += 1;
                        return ReadOutcome::Skipped { bytes: 0 };
                    }
                    _ => return ReadOutcome::Failed,
                }
            }
        };
        let metadata = match Metadata::from_file(&file) {
            Ok(metadata) => metadata,
            Err(_) => return ReadOutcome::Failed,
        };
        if !opened_file_matches(&metadata, candidate.identity) {
            counters.skipped_special += 1;
            return ReadOutcome::Skipped { bytes: 0 };
        }
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let remaining = allowance - total;
            let want = usize::try_from(remaining)
                .unwrap_or(usize::MAX)
                .min(buffer.len());
            if want == 0 {
                break;
            }
            match (&file).read(&mut buffer[..want]) {
                Ok(0) => break,
                Ok(count) => {
                    total += count as u64;
                    hasher.update(&buffer[..count]);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return ReadOutcome::Failed,
            }
        }
        let final_metadata = match Metadata::from_file(&file) {
            Ok(metadata) => metadata,
            Err(_) => return ReadOutcome::Failed,
        };
        let final_len = final_metadata.len();
        if !opened_file_matches(&final_metadata, candidate.identity) {
            counters.skipped_special += 1;
            return ReadOutcome::Skipped { bytes: total };
        }
        if final_len != metadata.len() || final_metadata.modified().ok() != metadata.modified().ok()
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
            mtime_millis: metadata_millis(&final_metadata),
        }
    }
}

/// Re-opens the parent chain from the anchor, caching the most recent chain.
#[derive(Default)]
struct ParentCache {
    prefix: Option<String>,
    chain: Vec<File>,
}

impl ParentCache {
    fn open(
        &mut self,
        anchor: &File,
        parent: &str,
        directories: &HashMap<String, FileIdentity>,
    ) -> std::io::Result<File> {
        if self.prefix.as_deref() != Some(parent) {
            let mut chain = Vec::new();
            let mut current = anchor.try_clone()?;
            if !parent.is_empty() {
                let mut prefix = String::new();
                for component in parent.split('/') {
                    if !prefix.is_empty() {
                        prefix.push('/');
                    }
                    prefix.push_str(component);
                    let expected = directories
                        .get(&prefix)
                        .ok_or_else(|| std::io::Error::other("unknown parent directory"))?;
                    current = open_verified_directory(&current, Path::new(component), *expected)?;
                    chain.push(current.try_clone()?);
                }
            } else {
                chain.push(current.try_clone()?);
            }
            self.prefix = Some(parent.to_string());
            self.chain = chain;
        }
        self.chain
            .last()
            .ok_or_else(|| std::io::Error::other("empty chain"))?
            .try_clone()
    }
}

fn open_file(directory: &File, name: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    options._cap_fs_ext_follow(FollowSymlinks::No);
    open(directory, name, &options)
}

fn open_verified_directory(
    directory: &File,
    name: &Path,
    expected: FileIdentity,
) -> std::io::Result<File> {
    let child = match open_dir_nofollow(directory, name) {
        Ok(child) => child,
        Err(error) => {
            if current_entry_matches(directory, name, expected, true)? {
                return Err(error);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "directory entry changed",
            ));
        }
    };
    let metadata = Metadata::from_file(&child)?;
    verify_directory(&metadata, expected)?;
    Ok(child)
}

fn expected_entry_race(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

fn is_reparse_point(metadata: &Metadata) -> bool {
    MetadataExt::file_attributes(metadata) & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn identity(metadata: &Metadata) -> Option<FileIdentity> {
    let volume_serial_number = metadata.volume_serial_number()?;
    let file_index = metadata.file_index()?;
    if file_index == 0 {
        return None;
    }
    Some(FileIdentity {
        volume_serial_number,
        file_index,
    })
}

fn opened_file_matches(metadata: &Metadata, expected: FileIdentity) -> bool {
    !is_reparse_point(metadata) && metadata.is_file() && identity(metadata) == Some(expected)
}

fn current_entry_matches(
    directory: &File,
    name: &Path,
    expected: FileIdentity,
    directory_entry: bool,
) -> std::io::Result<bool> {
    let metadata = stat(directory, name, FollowSymlinks::No)?;
    Ok(!is_reparse_point(&metadata)
        && identity(&metadata) == Some(expected)
        && metadata.is_dir() == directory_entry
        && (directory_entry || metadata.is_file()))
}

fn verify_directory(metadata: &Metadata, expected: FileIdentity) -> std::io::Result<()> {
    if is_reparse_point(metadata) || !metadata.is_dir() || identity(metadata) != Some(expected) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "directory identity changed",
        ));
    }
    Ok(())
}

fn metadata_millis(metadata: &Metadata) -> i64 {
    let Ok(modified) = metadata.modified() else {
        return 0;
    };
    let modified = modified.into_std();
    match modified.duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_millis() as i64,
        Err(error) => -(error.duration().as_millis() as i64),
    }
}

#[cfg(test)]
mod tests;

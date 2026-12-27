// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Per-poll ordering, budgets and checkpoints shared by both directory adapters.

use sha2::{Digest, Sha256};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use super::{DirectoryLimits, ScanCounters};
use crate::contracts::signals::{
    ExternalSignal, SignalFileState, SignalSourceError, SignalSourceId, SourceCursor, SourcePoll,
};
use crate::kernel::signal_headline::sanitise_headline;

impl DirectoryLimits {
    /// Larger files cannot fit even on a fresh poll and must be skipped.
    pub(super) fn file_cap(&self) -> u64 {
        self.max_file_bytes.min(self.max_total_bytes)
    }
}

/// Result of opening and hashing one candidate.
pub(super) enum ReadOutcome {
    /// The file was hashed within both budgets.
    Hashed {
        digest: [u8; 32],
        bytes: u64,
        mtime_millis: i64,
    },
    /// The file was skipped and counted; any bytes already read are still charged.
    Skipped { bytes: u64 },
    /// The remaining per-poll byte budget cannot hold this file; stop the scan here so the
    /// next poll resumes after the last processed file instead of reading a partial file.
    Budget,
    /// The candidate could not be observed reliably; committing would falsely report absence.
    Failed,
}

/// Keep the last successful counters visible while a poll runs. Both enumeration and
/// reads work on a private copy. The lock is held only to publish a successful result.
pub(super) fn with_poll_counters(
    published: &Mutex<ScanCounters>,
    scan: impl FnOnce(&mut ScanCounters) -> Result<SourcePoll, SignalSourceError>,
) -> Result<SourcePoll, SignalSourceError> {
    let mut pending = ScanCounters::default();
    let poll = scan(&mut pending)?;
    *published.lock().unwrap() = pending;
    Ok(poll)
}

/// Candidates expose only their UTF-8 relative path, with slash separators on both
/// platforms. The final segment supplies the headline on both platforms. The reader
/// retains the native handles and checks identity before hashing.
pub(super) fn scan_candidates<T: AsRef<str>>(
    source_id: &SignalSourceId,
    limits: &DirectoryLimits,
    cursor: Option<&SourceCursor>,
    counters: &mut ScanCounters,
    candidates: &mut [T],
    is_cancelled: &(dyn Fn() -> bool + Send + Sync),
    mut read: impl FnMut(&T, &mut ScanCounters, u64) -> ReadOutcome,
) -> Result<SourcePoll, SignalSourceError> {
    let resume_after = cursor.and_then(|cursor| cursor.resume_after.as_deref());
    // Byte order of the relative path, without locale, case folding or normalisation (A2).
    candidates.sort_unstable_by(|left, right| left.as_ref().cmp(right.as_ref()));

    let mut signals = Vec::new();
    let mut files = Vec::new();
    let mut manifest = Sha256::new();
    let mut total_bytes = 0u64;
    let mut budget_exhausted = false;
    let mut last_processed = None;

    for candidate in candidates.iter() {
        let path = candidate.as_ref();
        if is_cancelled() {
            return Err(SignalSourceError::Cancelled);
        }
        if resume_after.is_some_and(|point| path <= point) {
            continue;
        }
        // RFC 0229 §2 counts completed hashes. Both adapters cap all candidates,
        // including skips, at max_dir_entries_per_poll during enumeration.
        if counters.files_read >= limits.max_files_per_poll || total_bytes >= limits.max_total_bytes
        {
            budget_exhausted = true;
            break;
        }
        let remaining = limits.max_total_bytes - total_bytes;
        let allowance = limits.file_cap().min(remaining);
        match read(candidate, counters, allowance) {
            ReadOutcome::Hashed {
                digest,
                bytes,
                mtime_millis,
            } => {
                total_bytes += bytes;
                counters.files_read += 1;
                manifest.update((path.len() as u64).to_be_bytes());
                manifest.update(path.as_bytes());
                files.push(SignalFileState {
                    rel_path: path.to_owned(),
                    mtime_millis,
                    len: bytes as i64,
                    digest,
                });
                if bytes > 0 {
                    signals.push(ExternalSignal {
                        source_id: source_id.clone(),
                        key: path.to_owned(),
                        content_digest: digest,
                        headline: sanitise_headline(path.rsplit('/').next().unwrap_or_default()),
                        observed_at_millis: epoch_millis(),
                    });
                }
                last_processed = Some(path);
            }
            ReadOutcome::Skipped { bytes } => {
                total_bytes += bytes;
                // A skipped candidate is examined, not pending: advancing the checkpoint
                // past it keeps a repeatedly failing file from starving every later file.
                // It emits no row, so the leg stays placeable by the repository.
                last_processed = Some(path);
            }
            ReadOutcome::Budget => {
                // The scan stops here; the bytes already read are not committed and the
                // next poll starts with a fresh budget.
                budget_exhausted = true;
                break;
            }
            ReadOutcome::Failed => {
                return Err(SignalSourceError::Transport {
                    reason: "a directory entry could not be read reliably".to_string(),
                });
            }
        }
    }
    if is_cancelled() {
        return Err(SignalSourceError::Cancelled);
    }

    let manifest_digest = manifest.finalize();
    let cursor = SourceCursor {
        value: manifest_digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
        resume_after: if budget_exhausted {
            last_processed.map(str::to_owned)
        } else {
            None
        },
        ..Default::default()
    };
    if signals.is_empty() && !budget_exhausted {
        return Ok(SourcePoll::Unchanged { cursor, files });
    }
    Ok(SourcePoll::Changed {
        cursor,
        entries: signals,
        budget_exhausted,
        files,
    })
}

fn epoch_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::super::DirectorySourceConfig;
    use super::*;

    #[test]
    fn skipped_files_count_toward_enumeration_but_leave_hash_slots_available() {
        let root = tempfile::tempdir().unwrap();
        for name in ["a", "b"] {
            std::fs::write(root.path().join(name), b"oversized").unwrap();
        }
        for name in ["c", "d"] {
            std::fs::write(root.path().join(name), b"x").unwrap();
        }
        let source = DirectorySourceConfig::new(
            "inbox",
            root.path().to_str().unwrap(),
            DirectoryLimits {
                max_file_bytes: 1,
                max_files_per_poll: 1,
                max_dir_entries_per_poll: 4,
                ..DirectoryLimits::default()
            },
        )
        .unwrap()
        .build()
        .unwrap();

        let first = source.scan(None).unwrap();
        assert_eq!(source.counters().skipped_too_large, 2);
        assert_eq!(source.counters().files_read, 1);
        assert_eq!(first.files().len(), 1);
        assert_eq!(first.files()[0].rel_path, "c");
        assert_eq!(first.cursor().resume_after.as_deref(), Some("c"));
        let second = source.scan(Some(first.cursor())).unwrap();
        assert_eq!(second.files().len(), 1);
        assert_eq!(second.files()[0].rel_path, "d");
        assert_eq!(second.cursor().resume_after, None);
        assert_eq!(source.counters().skipped_too_large, 0);

        let prior = source.counters();
        std::fs::write(root.path().join("e"), b"oversized").unwrap();
        assert!(matches!(
            source.scan(None),
            Err(SignalSourceError::TooLarge { .. })
        ));
        assert_eq!(source.counters(), prior);
    }

    #[test]
    fn resume_after_a_charged_skip_without_losing_the_next_file() {
        let source = SignalSourceId::new("inbox").unwrap();
        let limits = DirectoryLimits {
            max_total_bytes: 5,
            max_file_bytes: 4,
            ..DirectoryLimits::default()
        };
        let mut candidates = ["sub/d", "c", "b", "a"];
        let mut counters = ScanCounters::default();
        let first = scan_candidates(
            &source,
            &limits,
            None,
            &mut counters,
            &mut candidates,
            &|| false,
            |&path, counters, allowance| match path {
                "a" => ReadOutcome::Hashed {
                    digest: [0; 32],
                    bytes: 0,
                    mtime_millis: 1,
                },
                "b" => {
                    assert_eq!(allowance, 4);
                    counters.skipped_special += 1;
                    ReadOutcome::Skipped { bytes: 3 }
                }
                "c" => {
                    assert_eq!(allowance, 2);
                    ReadOutcome::Budget
                }
                _ => panic!("read beyond the byte budget"),
            },
        )
        .unwrap();
        let SourcePoll::Changed {
            cursor,
            entries,
            files,
            budget_exhausted,
        } = first
        else {
            panic!("unfinished scan must carry a checkpoint");
        };
        assert!(budget_exhausted);
        assert!(entries.is_empty());
        assert_eq!(files.len(), 1);
        assert_eq!((files[0].rel_path.as_str(), files[0].len), ("a", 0));
        assert_eq!(counters.files_read, 1);
        assert_eq!(counters.skipped_special, 1);
        assert_eq!(cursor.resume_after.as_deref(), Some("b"));
        // SHA-256 of the eight-byte big-endian length 1 followed by the byte 'a'.
        assert_eq!(
            cursor.value,
            "3b196fd4907bedf51c3090e9835f2f7cb61e7ee1b2299ea3b8fed9b4183a822a"
        );

        let second = scan_candidates(
            &source,
            &limits,
            Some(&cursor),
            &mut ScanCounters::default(),
            &mut candidates,
            &|| false,
            |&path, _, _| {
                assert!(matches!(path, "c" | "sub/d"));
                ReadOutcome::Hashed {
                    digest: [7; 32],
                    bytes: 2,
                    mtime_millis: 3,
                }
            },
        )
        .unwrap();
        let SourcePoll::Changed {
            cursor,
            entries,
            budget_exhausted,
            ..
        } = second
        else {
            panic!("expected two files on continuation");
        };
        assert!(!budget_exhausted);
        assert!(cursor.resume_after.is_none());
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].key, "c");
        assert_eq!(entries[1].key, "sub/d");
        assert_eq!(entries[1].source_id, source);
        assert_eq!(entries[1].headline, "d");
        assert_eq!(entries[1].content_digest, [7; 32]);
    }

    #[test]
    fn cancellation_and_read_failures_discard_the_partial_poll() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let prior = ScanCounters {
            files_read: 7,
            skipped_too_large: 2,
            ..ScanCounters::default()
        };
        let published = Mutex::new(prior);
        for cancel in [false, true] {
            let cancelled = AtomicBool::new(false);
            let result = with_poll_counters(&published, |pending| {
                let result = scan_candidates(
                    &SignalSourceId::new("inbox").unwrap(),
                    &DirectoryLimits::default(),
                    None,
                    pending,
                    &mut ["a", "b", "c"],
                    &|| cancelled.load(Ordering::Relaxed),
                    |&path, counters, _| match path {
                        "a" => ReadOutcome::Hashed {
                            digest: [1; 32],
                            bytes: 1,
                            mtime_millis: 2,
                        },
                        "b" => {
                            counters.skipped_special += 1;
                            cancelled.store(cancel, Ordering::Relaxed);
                            ReadOutcome::Skipped { bytes: 0 }
                        }
                        _ => {
                            assert!(!cancel);
                            ReadOutcome::Failed
                        }
                    },
                );
                assert_eq!((pending.files_read, pending.skipped_special), (1, 1));
                assert_eq!(*published.lock().unwrap(), prior);
                result
            });
            if cancel {
                assert!(matches!(result, Err(SignalSourceError::Cancelled)));
            } else {
                assert!(matches!(result, Err(SignalSourceError::Transport { .. })));
            }
            assert_eq!(*published.lock().unwrap(), prior);
        }
    }

    #[test]
    fn native_source_preserves_previous_poll_counters_on_cancellation() {
        use crate::contracts::signals::BlockingSignalSourcePort;

        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("file"), b"data").unwrap();
        let source = DirectorySourceConfig::new(
            "inbox",
            root.path().to_str().unwrap(),
            DirectoryLimits::default(),
        )
        .unwrap()
        .build()
        .unwrap();
        source.scan(None).unwrap();
        let prior = source.counters();
        assert_eq!(prior.files_read, 1);
        assert!(matches!(
            source.poll_blocking(None, &|| true),
            Err(SignalSourceError::Cancelled)
        ));
        assert_eq!(source.counters(), prior);
    }
}

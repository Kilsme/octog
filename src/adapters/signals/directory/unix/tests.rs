// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::path::Path;

use super::*;
use crate::contracts::signals::{ExternalSignal, SignalFileState};

fn write(root: &Path, rel: &str, content: &[u8]) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn source(root: &Path) -> DirectorySource {
    DirectorySourceConfig::new("inbox", root.to_str().unwrap(), DirectoryLimits::default())
        .unwrap()
        .build()
        .unwrap()
}

fn changed(
    outcome: SourcePoll,
) -> (
    Vec<ExternalSignal>,
    SourceCursor,
    bool,
    Vec<SignalFileState>,
) {
    match outcome {
        SourcePoll::Changed {
            cursor,
            entries,
            budget_exhausted,
            files,
        } => (entries, cursor, budget_exhausted, files),
        other => panic!("expected changed, got {other:?}"),
    }
}

#[test]
fn baseline_yields_one_signal_per_non_empty_regular_file() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a.txt", b"a");
    write(&root, "empty.txt", b"");
    write(&root, "sub/b.txt", b"bb");
    #[cfg(unix)]
    std::os::unix::fs::symlink("/etc/hostname", root.join("escape")).unwrap();

    let source = source(&root);
    let debug = format!("{source:?}");
    assert!(debug.contains("inbox") && !debug.contains("root"));
    let (signals, cursor, budget_exhausted, files) = changed(source.scan(None).unwrap());
    assert_eq!(signals.len(), 2);
    assert_eq!(signals[0].key, "a.txt");
    assert_eq!(signals[1].key, "sub/b.txt");
    assert_eq!(signals[0].headline, "a.txt");
    assert_eq!(signals[1].headline, "b.txt");
    assert_eq!(
        files.len(),
        3,
        "the empty file has a state row but no signal"
    );
    assert_eq!(cursor.resume_after, None);
    assert!(!budget_exhausted);
    let counters = source.counters();
    assert_eq!(counters.files_read, 3);
    assert_eq!(counters.skipped_special, 1, "the symlink is never opened");
    assert!(source.root().ends_with("root"));
}

#[test]
fn same_mtime_and_length_with_different_content_is_a_new_digest() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a.txt", b"aaaa");
    let source = source(&root);
    let first = changed(source.scan(None).unwrap()).0;
    let metadata = fs::metadata(root.join("a.txt")).unwrap();
    let times = fs::FileTimes::new().set_modified(metadata.modified().unwrap());
    write(&root, "a.txt", b"bbbb");
    fs::File::options()
        .write(true)
        .open(root.join("a.txt"))
        .unwrap()
        .set_times(times)
        .unwrap();
    let second = changed(source.scan(None).unwrap()).0;
    assert_ne!(first[0].content_digest, second[0].content_digest);
    assert_eq!(first[0].key, second[0].key);
    assert!(first[0].observed_at_millis <= second[0].observed_at_millis);
}

#[test]
fn recreated_file_with_identical_content_has_the_same_identity() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a.txt", b"same");
    let source = source(&root);
    let first = changed(source.scan(None).unwrap()).0;
    fs::remove_file(root.join("a.txt")).unwrap();
    assert!(matches!(
        source.scan(None).unwrap(),
        SourcePoll::Unchanged { .. }
    ));
    write(&root, "a.txt", b"same");
    let recreated = changed(source.scan(None).unwrap()).0;
    assert_eq!(first[0].key, recreated[0].key);
    assert_eq!(first[0].content_digest, recreated[0].content_digest);
    write(&root, "a.txt", b"different");
    let edited = changed(source.scan(None).unwrap()).0;
    assert_ne!(first[0].content_digest, edited[0].content_digest);
}

#[cfg(unix)]
#[test]
fn entry_swapped_for_symlink_after_check_is_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a.txt", b"a");
    std::os::unix::fs::symlink("/etc/hostname", root.join("link")).unwrap();
    std::os::unix::fs::symlink("a.txt", root.join("inside")).unwrap();
    let source = source(&root);
    let (signals, _, _, _) = changed(source.scan(None).unwrap());
    assert_eq!(signals.len(), 1);
    assert_eq!(source.counters().skipped_special, 2);
}

#[test]
fn wide_tree_scan_does_not_lose_sibling_directories() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    for index in 0..128 {
        write(&root, &format!("dir{index:03}/entry.txt"), b"content");
    }
    let source = source(&root);
    let (signals, _, _, _) = changed(source.scan(None).unwrap());
    assert_eq!(signals.len(), 128);
}

#[test]
fn an_unreadable_directory_keeps_the_last_successful_counters_until_retry() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(root, "a", b"a");
    let mut source = source(root);
    source.scan(None).unwrap();
    let prior = source.counters();
    assert_eq!(prior.files_read, 1);

    // A non-directory descriptor fails enumeration even when the test runs as root.
    let file = fs::File::open(root.join("a")).unwrap();
    let anchor = std::mem::replace(
        &mut Arc::get_mut(&mut source.inner).unwrap().anchor,
        file.into(),
    );
    assert!(matches!(
        source.scan(None),
        Err(SignalSourceError::Transport { .. })
    ));
    assert_eq!(source.counters(), prior);
    Arc::get_mut(&mut source.inner).unwrap().anchor = anchor;
    write(root, "b", b"b");
    source.scan(None).unwrap();
    assert_eq!(source.counters().files_read, 2);
}

#[test]
fn cancellation_stops_directory_enumeration_before_file_reads() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a.txt", b"content");
    let source = source(&root);
    assert!(matches!(
        source.scan_with_cancellation(None, &|| true),
        Err(SignalSourceError::Cancelled)
    ));
    assert_eq!(source.counters().files_read, 0);
}

#[test]
fn replaced_parent_directory_is_rejected_before_file_read() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "sub/a.txt", b"original");
    let source = source(&root);
    let mut candidates = Vec::new();
    let mut directories = HashMap::new();
    let mut counters = ScanCounters::default();
    source
        .enumerate(&mut candidates, &mut directories, &mut counters)
        .unwrap();
    fs::rename(root.join("sub"), root.join("original")).unwrap();
    write(&root, "sub/a.txt", b"replacement");
    let candidate = candidates
        .iter()
        .find(|candidate| candidate.rel_path == "sub/a.txt")
        .unwrap();
    let outcome = source.read_candidate(
        candidate,
        &directories,
        &mut ParentCache::default(),
        &mut counters,
        64,
    );
    assert!(matches!(outcome, ReadOutcome::Skipped { bytes: 0 }));
    assert_eq!(counters.skipped_special, 1);
}

#[test]
fn read_result_uses_actual_bytes_instead_of_stale_candidate_length() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a.txt", b"content");
    let source = source(&root);
    let mut candidates = Vec::new();
    let mut directories = HashMap::new();
    let mut counters = ScanCounters::default();
    source
        .enumerate(&mut candidates, &mut directories, &mut counters)
        .unwrap();
    candidates[0].len = 0;
    let outcome = source.read_candidate(
        &candidates[0],
        &directories,
        &mut ParentCache::default(),
        &mut counters,
        64,
    );
    assert!(matches!(outcome, ReadOutcome::Hashed { bytes: 7, .. }));
}

#[test]
fn growth_beyond_the_remaining_budget_is_not_read_past_allowance() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a.txt", b"xx");
    let source = source(&root);
    let mut candidates = Vec::new();
    let mut directories = HashMap::new();
    let mut counters = ScanCounters::default();
    source
        .enumerate(&mut candidates, &mut directories, &mut counters)
        .unwrap();
    candidates[0].len = 1;
    let outcome = source.read_candidate(
        &candidates[0],
        &directories,
        &mut ParentCache::default(),
        &mut counters,
        1,
    );
    assert!(matches!(outcome, ReadOutcome::Budget));
}

#[cfg(unix)]
#[test]
fn fifo_entry_is_skipped_without_blocking() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a.txt", b"a");
    let fifo = root.join("pipe");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(status.success());
    let source = source(&root);
    let (signals, _, _, _) = changed(source.scan(None).unwrap());
    assert_eq!(signals.len(), 1);
    assert_eq!(source.counters().skipped_special, 1);
}

#[test]
fn oversized_file_is_skipped_without_signal() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "big.bin", vec![b'x'; 128].as_slice());
    write(&root, "small.txt", b"ok");
    let source = DirectorySourceConfig::new(
        "inbox",
        root.to_str().unwrap(),
        DirectoryLimits {
            max_file_bytes: 64,
            ..Default::default()
        },
    )
    .unwrap()
    .build()
    .unwrap();
    let (signals, _, _, files) = changed(source.scan(None).unwrap());
    assert_eq!(signals.len(), 1);
    assert_eq!(signals[0].key, "small.txt");
    assert_eq!(files.len(), 1);
    assert_eq!(source.counters().skipped_too_large, 1);
}

#[test]
fn enumeration_limits_are_too_large_without_state() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a/b/c.txt", b"x");
    let source = DirectorySourceConfig::new(
        "inbox",
        root.to_str().unwrap(),
        DirectoryLimits {
            max_depth: 1,
            ..Default::default()
        },
    )
    .unwrap()
    .build()
    .unwrap();
    assert_eq!(
        source.scan(None).unwrap_err(),
        SignalSourceError::TooLarge {
            reason: "directory depth exceeds max_depth".to_string()
        }
    );

    let source = DirectorySourceConfig::new(
        "inbox",
        root.to_str().unwrap(),
        DirectoryLimits {
            max_dir_entries_per_poll: 1,
            ..Default::default()
        },
    )
    .unwrap()
    .build()
    .unwrap();
    assert_eq!(
        source.scan(None).unwrap_err(),
        SignalSourceError::TooLarge {
            reason: "directory entries exceed max_dir_entries_per_poll".to_string()
        }
    );
}

#[test]
fn dot_entries_do_not_consume_the_real_entry_budget() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir_all(&root).unwrap();
    let source = DirectorySourceConfig::new(
        "inbox",
        root.to_str().unwrap(),
        DirectoryLimits {
            max_dir_entries_per_poll: 1,
            ..Default::default()
        },
    )
    .unwrap()
    .build()
    .unwrap();
    assert!(matches!(
        source.scan(None).unwrap(),
        SourcePoll::Unchanged { .. }
    ));
}

#[test]
fn only_expected_entry_races_are_skippable() {
    for errno in [
        rustix::io::Errno::NOENT,
        rustix::io::Errno::NOTDIR,
        rustix::io::Errno::LOOP,
    ] {
        let error = std::io::Error::from_raw_os_error(errno.raw_os_error());
        assert!(expected_entry_race(&error));
    }
    for errno in [rustix::io::Errno::ACCESS, rustix::io::Errno::MFILE] {
        let error = std::io::Error::from_raw_os_error(errno.raw_os_error());
        assert!(!expected_entry_race(&error));
    }
}

#[test]
fn budget_exhaustion_resumes_after_last_processed_file() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        write(&root, name, name.as_bytes());
    }
    let source = DirectorySourceConfig::new(
        "inbox",
        root.to_str().unwrap(),
        DirectoryLimits {
            max_files_per_poll: 2,
            ..Default::default()
        },
    )
    .unwrap()
    .build()
    .unwrap();

    let (first, cursor, exhausted, files) = changed(source.scan(None).unwrap());
    assert!(exhausted);
    assert_eq!(first.len(), 2);
    assert_eq!(files.len(), 2);
    assert_eq!(cursor.resume_after.as_deref(), Some("b.txt"));

    let (second, cursor, exhausted, files) = changed(source.scan(Some(&cursor)).unwrap());
    assert!(!exhausted, "the continuation finishes the tree");
    assert_eq!(
        second
            .iter()
            .map(|signal| signal.key.as_str())
            .collect::<Vec<_>>(),
        vec!["c.txt", "d.txt"]
    );
    assert_eq!(files.len(), 2);
    assert_eq!(cursor.resume_after, None);

    // After a finished continuation the next poll is a full scan again.
    let (third, _, exhausted, files) = changed(source.scan(Some(&cursor)).unwrap());
    assert!(
        exhausted,
        "the full scan spends its budget from the head again"
    );
    assert_eq!(third.len(), 2);
    assert_eq!(files.len(), 2);
    assert_eq!(third[0].key, "a.txt");
}

#[test]
fn change_before_the_continuation_point_is_detected_on_next_full_pass() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    for name in ["a.txt", "b.txt", "c.txt"] {
        write(&root, name, name.as_bytes());
    }
    let source = DirectorySourceConfig::new(
        "inbox",
        root.to_str().unwrap(),
        DirectoryLimits {
            max_files_per_poll: 1,
            ..Default::default()
        },
    )
    .unwrap()
    .build()
    .unwrap();
    let (_, cursor, exhausted, _) = changed(source.scan(None).unwrap());
    assert!(exhausted);
    write(&root, "a.txt", b"edited");
    let (second, cursor, exhausted, _) = changed(source.scan(Some(&cursor)).unwrap());
    assert_eq!(second[0].key, "b.txt");
    assert!(exhausted);
    let (third, cursor, _, _) = changed(source.scan(Some(&cursor)).unwrap());
    assert_eq!(third[0].key, "c.txt");
    assert_eq!(cursor.resume_after, None);
    let (fourth, _, _, _) = changed(source.scan(Some(&cursor)).unwrap());
    assert_eq!(fourth[0].key, "a.txt");
    assert_eq!(
        fourth[0].content_digest,
        <[u8; 32]>::from(Sha256::digest(b"edited"))
    );
}

#[test]
fn invalid_entry_bytes_are_counted_without_affecting_valid_names() {
    let mut counters = ScanCounters::default();
    assert_eq!(entry_name(c"fo\x80", &mut counters), None);
    assert_eq!(entry_name(c"a.txt", &mut counters), Some("a.txt"));
    assert_eq!(counters.skipped_non_utf8_name, 1);
}

#[test]
fn non_utf8_name_is_skipped_and_counted() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a.txt", b"a");
    use std::os::unix::ffi::OsStringExt;
    let bad = std::ffi::OsString::from_vec(vec![0x66, 0x6F, 0x80]);
    let created = fs::write(root.join(bad), b"x");
    #[cfg(target_os = "macos")]
    if let Err(error) = &created
        && error.raw_os_error() == Some(rustix::io::Errno::ILSEQ.raw_os_error())
    {
        let source = source(&root);
        let (signals, _, _, _) = changed(source.scan(None).unwrap());
        assert_eq!(signals.len(), 1);
        assert_eq!(source.counters().skipped_non_utf8_name, 0);
        return;
    }
    created.unwrap();
    let source = source(&root);
    let (signals, _, _, _) = changed(source.scan(None).unwrap());
    assert_eq!(signals.len(), 1);
    assert_eq!(source.counters().skipped_non_utf8_name, 1);
}

#[cfg(unix)]
#[test]
fn root_through_symlink_is_rejected_and_ancestor_symlinks_are_allowed() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a.txt", b"a");
    let link = temp.path().join("link");
    std::os::unix::fs::symlink(&root, &link).unwrap();
    assert_eq!(
        DirectorySourceConfig::new("inbox", link.to_str().unwrap(), DirectoryLimits::default())
            .unwrap_err(),
        invalid("root", "final component must not be a symlink")
    );
    // A symlink in the ancestors is resolved, the final component stays.
    let nested = link.join("sub");
    write(&nested, "b.txt", b"b");
    let config = DirectorySourceConfig::new(
        "inbox",
        nested.to_str().unwrap(),
        DirectoryLimits::default(),
    )
    .unwrap()
    .build()
    .unwrap();
    assert!(config.root().contains("root/sub"));
}

#[test]
fn equivalent_lexical_roots_have_the_same_persisted_text() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "sub/a.txt", b"a");
    let direct = source(&root);
    let with_parent = source(&root.join("sub/.."));
    assert_eq!(direct.root(), with_parent.root());
    assert_eq!(source(Path::new("/")).root(), "/");
}

#[test]
fn manifest_encoding_distinguishes_newlines_from_multiple_paths() {
    let temp = tempfile::tempdir().unwrap();
    let single = temp.path().join("single");
    let multiple = temp.path().join("multiple");
    write(&single, "a\nb", b"x");
    write(&multiple, "a", b"x");
    write(&multiple, "b", b"x");
    let single_cursor = changed(source(&single).scan(None).unwrap()).1;
    let multiple_cursor = changed(source(&multiple).scan(None).unwrap()).1;
    assert_ne!(single_cursor.value, multiple_cursor.value);
}

#[test]
fn replacing_the_root_after_validation_does_not_replace_the_anchor() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a.txt", b"original");
    let config =
        DirectorySourceConfig::new("inbox", root.to_str().unwrap(), DirectoryLimits::default())
            .unwrap();
    fs::rename(&root, temp.path().join("original")).unwrap();
    write(&root, "a.txt", b"replacement");
    let source = config.build().unwrap();
    let (signals, _, _, _) = changed(source.scan(None).unwrap());
    let expected_digest: [u8; 32] = Sha256::digest(b"original").into();
    assert_eq!(signals.len(), 1);
    assert_eq!(signals[0].content_digest, expected_digest);
}

#[test]
fn invalid_configuration_is_rejected_before_any_open() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a.txt", b"a");
    assert!(DirectorySourceConfig::new("inbox", "relative", DirectoryLimits::default()).is_err());
    assert!(
        DirectorySourceConfig::new("BAD", root.to_str().unwrap(), DirectoryLimits::default())
            .is_err()
    );
    assert!(
        DirectorySourceConfig::new(
            "inbox",
            root.to_str().unwrap(),
            DirectoryLimits {
                max_depth: 65,
                ..Default::default()
            }
        )
        .is_err()
    );
    assert!(
        DirectorySourceConfig::new(
            "inbox",
            root.to_str().unwrap(),
            DirectoryLimits {
                max_files_per_poll: 0,
                ..Default::default()
            }
        )
        .is_err()
    );
    let missing = root.join("missing");
    assert!(
        DirectorySourceConfig::new(
            "inbox",
            missing.to_str().unwrap(),
            DirectoryLimits::default()
        )
        .is_err()
    );
    let file = root.join("a.txt");
    assert!(
        DirectorySourceConfig::new("inbox", file.to_str().unwrap(), DirectoryLimits::default())
            .and_then(|config| config.build())
            .is_err()
    );
    let debug = format!(
        "{:?}",
        DirectorySourceConfig::new("inbox", root.to_str().unwrap(), DirectoryLimits::default())
            .unwrap()
    );
    assert!(debug.contains("inbox") && !debug.contains("root/a.txt"));
}

#[tokio::test]
async fn poll_wraps_the_blocking_scan() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a.txt", b"a");
    let source = source(&root);
    let outcome = source.poll(None).await.unwrap();
    assert!(matches!(outcome, SourcePoll::Changed { .. }));
}

#[test]
fn total_byte_budget_stops_before_overrunning_and_resumes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    for name in ["a.txt", "b.txt", "c.txt"] {
        write(&root, name, b"xxx");
    }
    let source = DirectorySourceConfig::new(
        "inbox",
        root.to_str().unwrap(),
        DirectoryLimits {
            max_total_bytes: 5,
            ..Default::default()
        },
    )
    .unwrap()
    .build()
    .unwrap();
    let (first, cursor, exhausted, files) = changed(source.scan(None).unwrap());
    assert!(exhausted);
    assert_eq!(
        first.len(),
        1,
        "the second 3-byte file does not fit the 2 remaining bytes"
    );
    assert_eq!(files.len(), 1);
    assert_eq!(cursor.resume_after.as_deref(), Some("a.txt"));

    let (second, cursor, exhausted, _) = changed(source.scan(Some(&cursor)).unwrap());
    assert!(exhausted);
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].key, "b.txt");
    assert_eq!(cursor.resume_after.as_deref(), Some("b.txt"));

    let (third, cursor, exhausted, _) = changed(source.scan(Some(&cursor)).unwrap());
    assert!(!exhausted);
    assert_eq!(third.len(), 1);
    assert_eq!(third[0].key, "c.txt");
    assert_eq!(cursor.resume_after, None);
}

#[test]
fn repeated_full_scans_see_new_files() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a.txt", b"a");
    let source = source(&root);
    assert_eq!(changed(source.scan(None).unwrap()).0.len(), 1);
    write(&root, "z.txt", b"z");
    let second = changed(source.scan(None).unwrap()).0;
    assert_eq!(
        second.len(),
        2,
        "the second scan must enumerate the root again"
    );
    write(&root, "m.txt", b"m");
    assert_eq!(changed(source.scan(None).unwrap()).0.len(), 3);
}

#[test]
fn file_larger_than_the_whole_poll_budget_is_skipped_not_retried_forever() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a.bin", vec![b'x'; 768].as_slice());
    write(&root, "b.txt", b"ok");
    let source = DirectorySourceConfig::new(
        "inbox",
        root.to_str().unwrap(),
        DirectoryLimits {
            max_file_bytes: 1024,
            max_total_bytes: 512,
            ..Default::default()
        },
    )
    .unwrap()
    .build()
    .unwrap();
    let (first, cursor, exhausted, _) = changed(source.scan(None).unwrap());
    assert!(!exhausted, "an unprocessable file must not stall the scan");
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].key, "b.txt");
    assert_eq!(cursor.resume_after, None);
    assert_eq!(source.counters().skipped_too_large, 1);
    let (second, _, exhausted, _) = changed(source.scan(Some(&cursor)).unwrap());
    assert!(!exhausted);
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].key, "b.txt");
}

#[test]
fn continuation_checkpoint_advances_past_skipped_candidates() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a.txt", b"aa");
    write(&root, "b.bin", vec![b'x'; 128].as_slice());
    write(&root, "c.txt", b"cc");
    let source = DirectorySourceConfig::new(
        "inbox",
        root.to_str().unwrap(),
        DirectoryLimits {
            max_file_bytes: 64,
            max_total_bytes: 3,
            ..Default::default()
        },
    )
    .unwrap()
    .build()
    .unwrap();
    let (first, cursor, exhausted, _) = changed(source.scan(None).unwrap());
    assert!(exhausted);
    assert_eq!(first[0].key, "a.txt");
    assert_eq!(
        cursor.resume_after.as_deref(),
        Some("b.bin"),
        "the skipped file is examined and the checkpoint moves past it"
    );
    let (second, cursor, exhausted, _) = changed(source.scan(Some(&cursor)).unwrap());
    assert!(!exhausted);
    assert_eq!(second[0].key, "c.txt");
    assert_eq!(cursor.resume_after, None);
}

#[cfg(target_os = "macos")]
#[test]
fn case_only_rename_is_a_new_signal_if_key_differs() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a.txt", b"same");
    let source = source(&root);
    let first = changed(source.scan(None).unwrap()).0;
    fs::rename(root.join("a.txt"), root.join("A.txt")).unwrap();
    let second = changed(source.scan(None).unwrap()).0;
    assert_eq!(second[0].key, "A.txt");
    assert_ne!(first[0].key, second[0].key);
    assert_eq!(first[0].content_digest, second[0].content_digest);
}

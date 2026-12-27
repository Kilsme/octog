// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::path::Path;
use std::process::Command;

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

fn enumerated(
    source: &DirectorySource,
) -> (Vec<Candidate>, HashMap<String, FileIdentity>, ScanCounters) {
    let mut candidates = Vec::new();
    let mut directories = HashMap::new();
    let mut counters = ScanCounters::default();
    source
        .enumerate(&mut candidates, &mut directories, &mut counters)
        .unwrap();
    (candidates, directories, counters)
}

fn create_junction(link: &Path, target: &Path) {
    let status = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .status()
        .unwrap();
    assert!(status.success(), "mklink /J must create the test junction");
}

#[test]
fn baseline_yields_one_signal_per_non_empty_regular_file() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a.txt", b"a");
    write(&root, "empty.txt", b"");
    write(&root, "sub/b.txt", b"bb");

    let source = source(&root);
    let debug = format!("{source:?}");
    assert!(debug.contains("inbox") && !debug.contains("root"));
    let (signals, cursor, budget_exhausted, files) = changed(source.scan(None).unwrap());
    assert_eq!(signals.len(), 2);
    assert_eq!(signals[0].key, "a.txt");
    assert_eq!(signals[1].key, "sub/b.txt");
    assert_eq!(signals[0].headline, "a.txt");
    assert_eq!(signals[1].headline, "b.txt");
    assert_eq!(files.len(), 3);
    assert_eq!(cursor.resume_after, None);
    assert!(!budget_exhausted);
    assert_eq!(source.counters().files_read, 3);
    assert!(source.root().ends_with("root"));
}

#[test]
fn windows_opens_relative_to_root_handle() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "sub/a.txt", b"original");
    let source = source(&root);
    let (candidates, directories, mut counters) = enumerated(&source);
    fs::rename(root.join("sub"), root.join("original")).unwrap();
    write(&root, "sub/a.txt", b"replacement");

    let outcome = source.read_candidate(
        &candidates[0],
        &directories,
        &mut ParentCache::default(),
        &mut counters,
        64,
    );
    assert!(matches!(outcome, ReadOutcome::Skipped { bytes: 0 }));
    assert_eq!(counters.skipped_special, 1);
}

#[test]
fn windows_reparse_point_substituted_after_stat_is_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let external = temp.path().join("external");
    write(&external, "secret.txt", b"secret");
    let root = temp.path().join("root");
    write(&root, "a.txt", b"original");
    let source = source(&root);
    let (candidates, directories, mut counters) = enumerated(&source);
    fs::remove_file(root.join("a.txt")).unwrap();
    create_junction(&root.join("a.txt"), &external);

    let outcome = source.read_candidate(
        &candidates[0],
        &directories,
        &mut ParentCache::default(),
        &mut counters,
        64,
    );
    assert!(matches!(outcome, ReadOutcome::Skipped { bytes: 0 }));
    assert_eq!(counters.skipped_special, 1);
    fs::remove_dir(root.join("a.txt")).unwrap();
}

#[test]
fn windows_parent_reparse_point_substituted_after_enumeration_is_skipped() {
    let temp = tempfile::tempdir().unwrap();
    let external = temp.path().join("external");
    write(&external, "secret.txt", b"secret");
    let root = temp.path().join("root");
    write(&root, "sub/a.txt", b"original");
    let source = source(&root);
    let (candidates, directories, mut counters) = enumerated(&source);
    fs::rename(root.join("sub"), root.join("original")).unwrap();
    create_junction(&root.join("sub"), &external);

    let outcome = source.read_candidate(
        &candidates[0],
        &directories,
        &mut ParentCache::default(),
        &mut counters,
        64,
    );
    assert!(matches!(outcome, ReadOutcome::Skipped { bytes: 0 }));
    assert_eq!(counters.skipped_special, 1);
    fs::remove_dir(root.join("sub")).unwrap();
}

#[test]
fn opened_external_regular_target_is_rejected_by_identity() {
    let temp = tempfile::tempdir().unwrap();
    let external = temp.path().join("external");
    write(&external, "secret.txt", b"secret");
    let root = temp.path().join("root");
    write(&root, "a.txt", b"original");
    let source = source(&root);
    let (candidates, _, _) = enumerated(&source);

    let external_parent = open_ambient_dir(&external, ambient_authority()).unwrap();
    let file = open_file(&external_parent, Path::new("secret.txt")).unwrap();
    let metadata = Metadata::from_file(&file).unwrap();

    assert!(metadata.is_file());
    assert!(!opened_file_matches(&metadata, candidates[0].identity));
}

#[test]
fn unc_roots_are_rejected_before_open() {
    for root in [r"\\server\share\inbox", r"\\?\UNC\server\share\inbox"] {
        assert_eq!(
            DirectorySourceConfig::new("inbox", root, DirectoryLimits::default()).unwrap_err(),
            invalid("root", "UNC roots are not supported")
        );
    }
}

#[test]
fn windows_file_replaced_between_stat_and_open_is_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a.txt", b"same");
    let source = source(&root);
    let (candidates, directories, mut counters) = enumerated(&source);
    fs::remove_file(root.join("a.txt")).unwrap();
    write(&root, "a.txt", b"same");

    let outcome = source.read_candidate(
        &candidates[0],
        &directories,
        &mut ParentCache::default(),
        &mut counters,
        64,
    );
    assert!(matches!(outcome, ReadOutcome::Skipped { bytes: 0 }));
    assert_eq!(counters.skipped_special, 1);
}

#[test]
fn windows_unchanged_volume_serial_and_file_index_is_accepted() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a.txt", b"content");
    let source = source(&root);
    let (candidates, directories, mut counters) = enumerated(&source);

    let outcome = source.read_candidate(
        &candidates[0],
        &directories,
        &mut ParentCache::default(),
        &mut counters,
        64,
    );
    assert!(matches!(outcome, ReadOutcome::Hashed { bytes: 7, .. }));
    assert_eq!(counters.skipped_special, 0);
}

#[test]
fn windows_changed_volume_serial_or_file_index_is_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a.txt", b"content");
    let source = source(&root);
    let (mut candidates, directories, mut counters) = enumerated(&source);
    let original = candidates[0].identity;

    candidates[0].identity.volume_serial_number = original.volume_serial_number.wrapping_add(1);
    let outcome = source.read_candidate(
        &candidates[0],
        &directories,
        &mut ParentCache::default(),
        &mut counters,
        64,
    );
    assert!(matches!(outcome, ReadOutcome::Skipped { bytes: 0 }));

    candidates[0].identity = original;
    candidates[0].identity.file_index = original.file_index.wrapping_add(1);
    let outcome = source.read_candidate(
        &candidates[0],
        &directories,
        &mut ParentCache::default(),
        &mut counters,
        64,
    );
    assert!(matches!(outcome, ReadOutcome::Skipped { bytes: 0 }));
    assert_eq!(counters.skipped_special, 2);
}

#[test]
fn junction_entry_is_skipped() {
    let temp = tempfile::tempdir().unwrap();
    let external = temp.path().join("external");
    write(&external, "secret.txt", b"secret");
    let root = temp.path().join("root");
    write(&root, "a.txt", b"a");
    create_junction(&root.join("junction"), &external);

    let source = source(&root);
    let (signals, _, _, _) = changed(source.scan(None).unwrap());
    assert_eq!(signals.len(), 1);
    assert_eq!(signals[0].key, "a.txt");
    assert_eq!(source.counters().skipped_special, 1);
    fs::remove_dir(root.join("junction")).unwrap();
}

#[test]
fn root_through_junction_is_rejected_and_ancestor_junctions_are_allowed() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "sub/a.txt", b"a");
    let link = temp.path().join("link");
    create_junction(&link, &root);

    assert_eq!(
        DirectorySourceConfig::new("inbox", link.to_str().unwrap(), DirectoryLimits::default())
            .unwrap_err(),
        invalid("root", "final component must not be a reparse point")
    );
    let nested = source(&link.join("sub"));
    assert!(nested.root().ends_with("root\\sub"));
    assert_eq!(changed(nested.scan(None).unwrap()).0.len(), 1);
    fs::remove_dir(link).unwrap();
}

#[test]
fn a_sharing_violation_keeps_the_last_successful_counters_until_retry() {
    use std::os::windows::fs::OpenOptionsExt;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(root, "a", b"a");
    write(root, "b", b"b");
    let source = source(root);
    source.scan(None).unwrap();
    let prior = source.counters();
    assert_eq!(prior.files_read, 2);

    let exclusive = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(root.join("b"))
        .unwrap();
    assert!(matches!(
        source.scan(None),
        Err(SignalSourceError::Transport { .. })
    ));
    assert_eq!(source.counters(), prior);
    drop(exclusive);
    write(root, "c", b"c");
    source.scan(None).unwrap();
    assert_eq!(source.counters().files_read, 3);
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
fn wide_tree_scan_does_not_lose_sibling_directories() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    for index in 0..128 {
        write(&root, &format!("dir{index:03}/entry.txt"), b"content");
    }
    let source = source(&root);
    assert_eq!(changed(source.scan(None).unwrap()).0.len(), 128);
}

#[test]
fn read_result_uses_actual_bytes_instead_of_stale_candidate_length() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    write(&root, "a.txt", b"content");
    let source = source(&root);
    let (mut candidates, directories, mut counters) = enumerated(&source);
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
    let (mut candidates, directories, mut counters) = enumerated(&source);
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
    assert!(!exhausted);
    assert_eq!(
        second
            .iter()
            .map(|signal| signal.key.as_str())
            .collect::<Vec<_>>(),
        vec!["c.txt", "d.txt"]
    );
    assert_eq!(files.len(), 2);
    assert_eq!(cursor.resume_after, None);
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
    let (first, cursor, exhausted, _) = changed(source.scan(None).unwrap());
    assert!(exhausted);
    assert_eq!(first.len(), 1);
    assert_eq!(cursor.resume_after.as_deref(), Some("a.txt"));

    let (second, cursor, exhausted, _) = changed(source.scan(Some(&cursor)).unwrap());
    assert!(exhausted);
    assert_eq!(second[0].key, "b.txt");
    assert_eq!(cursor.resume_after.as_deref(), Some("b.txt"));

    let (third, cursor, exhausted, _) = changed(source.scan(Some(&cursor)).unwrap());
    assert!(!exhausted);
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
    assert_eq!(changed(source.scan(None).unwrap()).0.len(), 2);
    write(&root, "m.txt", b"m");
    assert_eq!(changed(source.scan(None).unwrap()).0.len(), 3);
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
    assert!(matches!(
        source.poll(None).await.unwrap(),
        SourcePoll::Changed { .. }
    ));
}

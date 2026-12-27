// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! The process adapter's tree termination against a real process tree.

mod common;

use std::path::PathBuf;
use std::time::Duration;

use common::wait_for_file;
use octog_supervisor::adapters::process::TokioProcessRunner;
use octog_supervisor::contracts::{Child, ProcessRunner, SpawnRequest};

/// Spawns the fake child with a scenario argument and `--pidfile <leader>`; returns the handle
/// and the leader pid file.
fn spawn(scenario: &str, argument: &str, extra: &[&str]) -> (Box<dyn Child>, PathBuf) {
    let pidfile = std::env::temp_dir().join(format!(
        "octog-leader-{}-{scenario}.pid",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&pidfile);
    let mut words = vec![
        common::path(&common::fake_child_exe()),
        "fake-child".to_owned(),
        scenario.to_owned(),
        argument.to_owned(),
        "--pidfile".to_owned(),
        common::path(&pidfile),
    ];
    words.extend(extra.iter().map(|word| (*word).to_owned()));
    let program = words.remove(0);
    let child = TokioProcessRunner
        .spawn(&SpawnRequest {
            program,
            args: words,
            env: Vec::new(),
            current_dir: None,
        })
        .expect("spawn");
    (child, pidfile)
}

/// An already exited leader cannot expose a taskkill helper that fails at startup.
#[cfg(windows)]
#[tokio::test]
async fn kill_tree_reaps_a_live_windows_child() {
    let (mut child, pidfile) = spawn("hang", "", &[]);
    let pid = child.id();
    let started = wait_for_file(&pidfile).await;
    let _ = std::fs::remove_file(pidfile);
    assert_eq!(started, pid.to_string().as_bytes());
    assert!(common::process_alive(pid));

    child
        .kill_tree(Duration::from_secs(10))
        .await
        .expect("taskkill must stop the running child within the bound");
    assert!(!common::process_alive(pid));
}

/// The reaped leader is not the tree: a descendant that ignores `TERM` must be killed too.
#[cfg(unix)]
#[tokio::test]
async fn kill_tree_removes_a_term_ignoring_descendant_after_the_leader_is_gone() {
    let descendant_pidfile =
        std::env::temp_dir().join(format!("octog-descendant-{}.pid", std::process::id()));
    let _ = std::fs::remove_file(&descendant_pidfile);
    let bind = format!("127.0.0.1:{}", common::free_port());
    let (mut child, _leader) = spawn(
        "tree",
        &common::path(&descendant_pidfile),
        &["--bind", &bind],
    );
    let pid = String::from_utf8(wait_for_file(&descendant_pidfile).await).expect("pid file");
    let descendant_pid: u32 = pid.trim().parse().expect("pid");
    assert!(
        common::process_alive(descendant_pid),
        "the descendant runs before the kill"
    );

    child
        .kill_tree(Duration::from_secs(10))
        .await
        .expect("the tree is gone within the bound");

    // `kill_tree` resolves only once the group has no member left (`kill -0` reports `ESRCH`),
    // so no retry loop is needed here: a surviving descendant is a failure, not a slow exit.
    assert!(
        !common::process_alive(descendant_pid),
        "a `TERM`-ignoring descendant is gone when kill_tree resolves"
    );
    let _ = std::fs::remove_file(&descendant_pidfile);
}

/// A leader that already exited (and was waited on) still allows a bounded, successful cleanup.
#[tokio::test]
async fn kill_tree_of_an_exited_leader_is_ok_and_bounded() {
    let (mut child, _leader) = spawn("exit", "0", &[]);
    let code = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("the child exits")
        .expect("exit code");
    assert_eq!(code, 0);
    let cleaned = tokio::time::timeout(
        Duration::from_secs(10),
        child.kill_tree(Duration::from_secs(5)),
    )
    .await
    .expect("kill_tree honours its bound");
    assert_eq!(cleaned, Ok(()));
}

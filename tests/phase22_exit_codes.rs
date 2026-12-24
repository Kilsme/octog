// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Exit codes 2 / 3 / 4 of #278 (RFC 0269 §4a), exercised against the real `octog` binary.

mod common;
mod support;

use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};

use octog::bootstrap::LEASE_FILE_NAME;
use support::{free_port, spawn, wait_healthy};

fn run_to_exit(data_dir: &Path, bind: &str) -> (i32, String) {
    let child = Command::new(env!("CARGO_BIN_EXE_octog"))
        .env("OCTOG_DATA_DIR", data_dir)
        .env("OCTOG_SERVICE_BIND", bind)
        .env_remove("OCTOG_SIGNAL_SOURCES_FILE")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn octog");
    let output = child.wait_with_output().expect("wait for octog");
    (
        output.status.code().expect("exit code"),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn configuration_error_exits_with_2() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (code, stderr) = run_to_exit(dir.path(), "not a socket address");
    assert_eq!(code, 2, "stderr: {stderr}");
    assert!(
        !dir.path().join(LEASE_FILE_NAME).exists(),
        "a configuration error claims no lease"
    );
}

#[test]
fn occupied_listen_address_exits_with_4() {
    let dir = tempfile::tempdir().expect("tempdir");
    let held = TcpListener::bind("127.0.0.1:0").expect("hold the port");
    let port = held.local_addr().expect("address").port();
    let (code, stderr) = run_to_exit(dir.path(), &format!("127.0.0.1:{port}"));
    assert_eq!(code, 4, "stderr: {stderr}");
    assert!(
        !dir.path().join(LEASE_FILE_NAME).exists(),
        "a failed start releases its lease"
    );
}

#[tokio::test]
async fn evolution_preflight_rejection_exits_with_2() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sources = dir.path().join("sources.yaml");
    std::fs::write(
        &sources,
        common::settings::evolution_yaml(
            &"b".repeat(40),
            "src/runtime",
            Some(common::settings::ToolLimits {
                cpu_count: 1.0,
                memory_bytes: 268_435_456,
                process_limit: 64,
                timeout_millis: 30_000,
            }),
        ),
    )
    .expect("sources file");
    let sources = sources.to_str().expect("utf-8 path").to_string();
    // The Core source is the build-time workspace. On a linked worktree (a `.git` file) the
    // preflight rejects the configuration and the binary must exit with 2. On a primary
    // checkout it passes and serves: there is no exit code to assert on that host, so the
    // test proves the binary actually started (a healthy `/healthz`) before stopping it.
    let primary_checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join(".git").is_dir();
    if primary_checkout {
        let mut running = spawn(
            dir.path(),
            free_port(),
            &[("OCTOG_SIGNAL_SOURCES_FILE", sources.as_str())],
        );
        let health = wait_healthy(&mut running).await;
        assert!(health.is_object(), "health JSON: {health}");
        let status = running.stop();
        assert!(!status.success(), "the instance was killed: {status}");
        return;
    }

    let mut child = Command::new(env!("CARGO_BIN_EXE_octog"))
        .env("OCTOG_DATA_DIR", dir.path())
        .env("OCTOG_SERVICE_BIND", format!("127.0.0.1:{}", free_port()))
        .env("OCTOG_SIGNAL_SOURCES_FILE", &sources)
        .env_remove("OCTOG_BOOT_ID")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn octog");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let output = loop {
        if child.try_wait().expect("poll octog").is_some() {
            break child.wait_with_output().expect("output");
        }
        assert!(
            std::time::Instant::now() < deadline,
            "octog did not exit within the deadline: the preflight did not reject the configuration"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    let status = output.status;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(status.code(), Some(2), "stderr: {stderr}");
    assert!(
        stderr.contains("evolution"),
        "the rejection names the section: {stderr}"
    );
    assert!(
        !dir.path().join(LEASE_FILE_NAME).exists(),
        "the lease claimed before the preflight is released on exit"
    );
}
#[tokio::test]
async fn lease_conflict_exits_with_3_and_a_stale_lease_is_replaced() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut running = spawn(dir.path(), free_port(), &[]);
    wait_healthy(&mut running).await;
    assert!(dir.path().join(LEASE_FILE_NAME).is_file());

    let (code, stderr) = run_to_exit(dir.path(), &format!("127.0.0.1:{}", free_port()));
    assert_eq!(code, 3, "stderr: {stderr}");
    assert!(
        stderr.contains("leased by another octog instance"),
        "stderr: {stderr}"
    );

    // After the owner is gone its pid is dead: the next start replaces the stale lease.
    let status = running.stop();
    assert!(!status.success(), "the instance was killed: {status}");
    assert!(
        dir.path().join(LEASE_FILE_NAME).is_file(),
        "an unclean stop leaves the lease file behind"
    );
    let mut replacement = spawn(dir.path(), free_port(), &[]);
    wait_healthy(&mut replacement).await;
    let lease = std::fs::read_to_string(dir.path().join(LEASE_FILE_NAME)).expect("lease file");
    assert!(
        lease.contains(&format!(r#""pid":{}"#, replacement.pid())),
        "{lease}"
    );
    replacement.stop();
}

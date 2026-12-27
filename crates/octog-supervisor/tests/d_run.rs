// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! D-01…D-11 of RFC 0269 §12 with the fake child, the real adapters and temporary Git
//! repositories: each test drives `run` end to end and checks the checkout, the counters and the
//! exit code.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::{
    Repo, child_command, eventually, kill_process, parse, path, pid_from, process_alive,
    rebuild_command, supervise, supervise_with,
};
use octog_supervisor::bootstrap::run::{
    self, EXIT_CHILD_CONFIG_ERROR, EXIT_CHILD_EXITED, EXIT_HEALTHY, EXIT_LEASE_CONFLICT,
    EXIT_NOT_ELIGIBLE, EXIT_PORT_OCCUPIED, EXIT_REDIRECT_REJECTED, EXIT_ROLLBACK_FAILED,
    EXIT_UNHEALTHY_TIMEOUT,
};
use octog_supervisor::contracts::{GitCheckout, PortError, WorktreeStatus};
use octog_supervisor::domain::decision::{
    ExitClass, RollbackEligibility, RollbackTrace, StopReason,
};
use tokio_util::sync::CancellationToken;

/// Config text plus a listener that keeps `bind` reserved until the caller drops it right before
/// `supervise` (see `common::reserved_port`).
fn setup(
    repo: &Repo,
    scenario: &str,
    argument: &str,
    extra: &str,
) -> (String, std::net::TcpListener) {
    let (bind, reserved) = common::reserved_port();
    let text = common::config_text(
        repo,
        &bind,
        &child_command(scenario, argument, &bind, extra),
        &rebuild_command(&repo.temp.path().join("marker")),
    );
    (text, reserved)
}

fn reason(outcome: &run::RunOutcome) -> StopReason {
    outcome.state.stop_reason().cloned().expect("stopped")
}

#[tokio::test]
async fn d01_old_process_answering_after_spawn_is_boot_mismatch_not_healthy() {
    let repo = Repo::new();
    let (text, port) = setup(&repo, "foreign", &repo.candidate, "");
    drop(port);
    let outcome = supervise(&parse(&text), &repo.environment()).await;
    assert_eq!(
        outcome.diagnostics.verdict,
        "UnhealthyBootMismatch",
        "{}",
        outcome.diagnostics.to_json_line()
    );
    // Without an anchor nothing is rolled back; the checkout is untouched and the child is gone.
    assert_eq!(
        reason(&outcome),
        StopReason::NotEligible(RollbackEligibility::AnchorMissing)
    );
    assert_eq!(outcome.exit_code, EXIT_NOT_ELIGIBLE);
    assert_eq!(repo.head(), repo.candidate);
    assert_eq!(outcome.diagnostics.counters.rollbacks, 0);
    assert_eq!(
        outcome
            .diagnostics
            .observed
            .as_ref()
            .map(|o| o.boot_id.as_str()),
        Some("0123456789abcdef0123456789abcdef")
    );
}

#[tokio::test]
async fn d02_occupied_port_stops_without_reset() {
    let repo = Repo::new();
    repo.write_anchor();
    // An old process owns the port and answers with its own boot identity.
    let (bind, listener) = common::bind_ephemeral().await;
    let old = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut request = [0u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut request).await;
            let body = "{\"status\":\"ok\",\"version\":\"old\",\"commit\":\"0123456789abcdef0123456789abcdef01234567\",\"boot_id\":\"ffffffffffffffffffffffffffffffff\"}";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, response.as_bytes()).await;
        }
    });
    let pidfile = repo.temp.path().join("pid");
    let text = common::config_text(
        &repo,
        &bind,
        &child_command("hang", "", &bind, &format!("--pidfile {}", path(&pidfile))),
        &rebuild_command(&repo.temp.path().join("marker")),
    );
    let outcome = supervise(&parse(&text), &repo.environment()).await;
    old.abort();
    assert_eq!(outcome.diagnostics.verdict, "PortOccupied");
    assert_eq!(outcome.exit_code, EXIT_PORT_OCCUPIED);
    assert_eq!(repo.head(), repo.candidate, "no reset");
    assert_eq!(outcome.diagnostics.counters.rollbacks, 0);
    assert!(!pidfile.exists(), "the child is never spawned");
    assert!(outcome.diagnostics.probe.requests <= 1);
}

#[tokio::test]
async fn d03_child_exit_code_4_is_port_occupied_without_reset() {
    let repo = Repo::new();
    repo.write_anchor();
    for (code, verdict, exit_code) in [
        (4, "PortOccupied", EXIT_PORT_OCCUPIED),
        (3, "LeaseConflict", EXIT_LEASE_CONFLICT),
        (2, "ConfigError", EXIT_CHILD_CONFIG_ERROR),
    ] {
        let (text, port) = setup(&repo, "exit", &code.to_string(), "");
        drop(port);
        let outcome = supervise(&parse(&text), &repo.environment()).await;
        assert_eq!(outcome.diagnostics.verdict, verdict, "exit code {code}");
        assert_eq!(outcome.exit_code, exit_code, "exit code {code}");
        assert_eq!(outcome.diagnostics.child.exit_code, Some(code));
        assert_eq!(
            outcome.diagnostics.counters.rollbacks, 0,
            "exit code {code}"
        );
        assert_eq!(repo.head(), repo.candidate, "exit code {code}: no reset");
    }
}

#[tokio::test]
async fn d04_eligible_run_resets_rebuilds_restarts_once_then_stops() {
    let repo = Repo::new();
    repo.write_anchor();
    let marker = repo.temp.path().join("marker");
    let (text, port) = setup(&repo, "foreign", &repo.candidate, "");
    drop(port);
    let outcome = supervise(&parse(&text), &repo.environment()).await;
    // The restarted child is still foreign: one rollback, one rebuild, one restart, then Stop.
    assert_eq!(outcome.diagnostics.verdict, "UnhealthyBootMismatch");
    assert_eq!(
        reason(&outcome),
        StopReason::NotEligible(RollbackEligibility::RollbackBudgetExhausted)
    );
    assert_eq!(outcome.exit_code, EXIT_NOT_ELIGIBLE);
    assert_eq!(outcome.diagnostics.rollback, RollbackTrace::RolledBack);
    assert_eq!(outcome.diagnostics.counters.rollbacks, 1);
    assert_eq!(outcome.diagnostics.counters.rebuilds, 1);
    assert_eq!(outcome.diagnostics.counters.restarts, 1);
    assert_eq!(repo.head(), repo.stable, "reset to the anchor commit");
    let written = std::fs::read_to_string(&marker).expect("the rebuild ran once");
    assert!(written.contains(&format!("OCTOG_COMMIT={}", repo.stable)));
    assert!(
        !written.contains("OPENAI_API_KEY"),
        "no LLM key reaches the rebuild"
    );
}

#[tokio::test]
async fn d04b_a_worktree_dirtied_by_the_child_is_refused_by_e4_without_reset() {
    let repo = Repo::new();
    repo.write_anchor();
    let marker = repo.temp.path().join("marker");
    let (text, port) = setup(
        &repo,
        "foreign",
        &repo.candidate,
        &format!("--touch {}", path(&repo.checkout.join("app.txt"))),
    );
    drop(port);
    let outcome = supervise(&parse(&text), &repo.environment()).await;
    assert_eq!(
        reason(&outcome),
        StopReason::NotEligible(RollbackEligibility::WorktreeDirty)
    );
    assert_eq!(outcome.exit_code, EXIT_NOT_ELIGIBLE);
    assert_eq!(repo.head(), repo.candidate, "no reset on a dirty re-check");
    assert!(!marker.exists(), "no rebuild without a reset");
    assert_eq!(outcome.diagnostics.counters.rebuilds, 0);
}

/// Delegates to the real adapter but reports the worktree dirty from the second `status` call
/// on: the first call is E4 at eligibility, the second the re-check right after the child died.
struct DirtyOnRecheck(CliGit);

impl GitCheckout for DirtyOnRecheck {
    fn head(&self) -> Result<String, PortError> {
        self.0.head()
    }
    fn first_parent(&self) -> Result<Option<String>, PortError> {
        self.0.first_parent()
    }
    fn status(&self) -> Result<WorktreeStatus, PortError> {
        STATUS_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut status = self.0.status()?;
        if STATUS_CALLS.load(std::sync::atomic::Ordering::SeqCst) >= 2 {
            status.clean = false;
        }
        Ok(status)
    }
    fn toplevel(&self) -> Result<std::path::PathBuf, PortError> {
        self.0.toplevel()
    }
    fn reset_hard(&self, commit: &str) -> Result<(), PortError> {
        self.0.reset_hard(commit)
    }
}

static STATUS_CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[tokio::test]
async fn d04c_pre_reset_recheck_refuses_a_worktree_dirtied_between_e4_and_the_kill() {
    let repo = Repo::new();
    repo.write_anchor();
    let marker = repo.temp.path().join("marker");
    let (text, port) = setup(&repo, "foreign", &repo.candidate, "");
    drop(port);
    let config = parse(&text);
    let env = repo.environment();
    let lookup = common::lookup(&env);
    STATUS_CALLS.store(0, std::sync::atomic::Ordering::SeqCst);
    let outcome = run::run(
        &config,
        &lookup as run::EnvLookup<'_>,
        &octog_supervisor::adapters::process::TokioProcessRunner,
        &octog_supervisor::adapters::probe::ReqwestProber::new().expect("prober"),
        &DirtyOnRecheck(CliGit::new(&config.checkout)),
        &octog_supervisor::adapters::anchor::FileAnchorStore::new(&repo.data_dir),
        &octog_supervisor::adapters::clock::SystemClock,
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(
        reason(&outcome),
        StopReason::RollbackFailed(RollbackEligibility::WorktreeDirty)
    );
    assert_eq!(outcome.exit_code, EXIT_ROLLBACK_FAILED);
    assert_eq!(
        outcome.diagnostics.counters.rollbacks, 1,
        "the reset was decided"
    );
    assert_eq!(repo.head(), repo.candidate, "but not executed");
    assert!(!marker.exists(), "no rebuild without a reset");
}

#[tokio::test]
async fn d05_healthy_after_rollback_exits_zero() {
    let repo = Repo::new();
    repo.write_anchor();
    let marker = repo.temp.path().join("marker");
    let pidfile = repo.temp.path().join("pid");
    // The child is foreign until the rebuild wrote the marker, then healthy at the anchor commit.
    let (text, port) = setup(
        &repo,
        "after-marker",
        &repo.stable,
        &format!("--marker {} --pidfile {}", path(&marker), path(&pidfile)),
    );
    drop(port);
    let outcome = supervise(&parse(&text), &repo.environment()).await;
    // The healthy restarted child is detached on purpose: end it before asserting.
    kill_process(pid_from(&pidfile));
    assert_eq!(outcome.exit_code, EXIT_HEALTHY, "{:?}", outcome.diagnostics);
    assert_eq!(outcome.diagnostics.verdict, "Healthy");
    assert_eq!(outcome.diagnostics.rollback, RollbackTrace::RolledBack);
    assert_eq!(repo.head(), repo.stable);
    let written = std::fs::read_to_string(&marker).expect("rebuild");
    assert!(written.contains(&format!("OCTOG_COMMIT={}", repo.stable)));
    assert_eq!(
        outcome
            .diagnostics
            .expected
            .as_ref()
            .map(|e| e.commit.as_str()),
        Some(repo.stable.as_str())
    );
}

#[tokio::test]
async fn d06_cancel_kills_child_tree_within_bound() {
    let repo = Repo::new();
    repo.write_anchor();
    let pidfile = repo.temp.path().join("pid");
    let (text, port) = setup(&repo, "hang", "", &format!("--pidfile {}", path(&pidfile)));
    let config = parse(&text);
    let env = repo.environment();
    drop(port);
    let cancel = CancellationToken::new();
    // Startup has its own bound. Measure cancellation from the signal itself.
    let (outcome, cancelled_at) = tokio::join!(supervise_with(&config, &env, &cancel), async {
        common::wait_for_file(&pidfile).await;
        let now = Instant::now();
        cancel.cancel();
        now
    });
    let elapsed = cancelled_at.elapsed();
    assert_eq!(reason(&outcome), StopReason::Cancelled);
    assert_eq!(outcome.exit_code, run::EXIT_CANCELLED);
    assert!(elapsed < Duration::from_secs(10), "bounded: {elapsed:?}");
    let pid = pid_from(&pidfile);
    assert!(eventually(|| !process_alive(pid)), "the child tree is gone");
    assert_eq!(repo.head(), repo.candidate, "no decision after a cancel");
    let line = outcome.diagnostics.to_json_line();
    for secret in [
        path(&repo.root),
        "sk-test-secret-value".to_owned(),
        "fake-model".to_owned(),
        "OCTOG_LLM".to_owned(),
        path(&repo.data_dir),
    ] {
        assert!(
            !line.contains(&secret),
            "diagnostics leak {secret:?}: {line}"
        );
    }
}

#[tokio::test]
async fn d08_child_exit_before_deadline_is_classified_within_bound() {
    let repo = Repo::new();
    repo.write_anchor();
    let (text, port) = setup(&repo, "exit", "7", "");
    drop(port);
    let started = Instant::now();
    let outcome = supervise(&parse(&text), &repo.environment()).await;
    // The supervisor records the exit before cleaning up the tree. Windows runs
    // taskkill even for a reaped leader, with a separate deadline for that pass.
    let classification = Duration::from_millis(outcome.diagnostics.child.ran_millis);
    let bound = Duration::from_secs(3);
    assert!(
        classification < bound,
        "exit classification: {classification:?}"
    );
    let total_bound = if cfg!(windows) {
        bound + run::KILL_BOUND
    } else {
        bound
    };
    let elapsed = started.elapsed();
    assert!(elapsed < total_bound, "including cleanup: {elapsed:?}");
    assert_eq!(outcome.diagnostics.verdict, "Exited");
    assert_eq!(outcome.exit_code, EXIT_CHILD_EXITED);
    assert_eq!(outcome.diagnostics.child.exit_code, Some(7));
    assert_eq!(reason(&outcome), StopReason::Verdict(ExitClass::Exited(7)));
    assert_eq!(outcome.diagnostics.counters.rollbacks, 0);
    assert_eq!(repo.head(), repo.candidate);
}

#[tokio::test]
async fn d09_rebuild_env_forwards_toolchain_but_never_llm_keys() {
    let repo = Repo::new();
    repo.write_anchor();
    let marker = repo.temp.path().join("marker");
    let (text, port) = setup(&repo, "foreign", &repo.candidate, "");
    drop(port);
    let outcome = supervise(&parse(&text), &repo.environment()).await;
    assert_eq!(outcome.diagnostics.counters.rebuilds, 1);
    let written = std::fs::read_to_string(&marker).expect("rebuild");
    let names: Vec<&str> = written.lines().filter(|line| !line.contains('=')).collect();
    for expected in ["PATH", "CARGO_HOME", "RUSTUP_HOME", "OCTOG_COMMIT"] {
        assert!(names.contains(&expected), "{expected} missing: {written}");
    }
    for forbidden in [
        "OPENAI_API_KEY",
        "OCTOG_LLM_BASE_URL",
        "OCTOG_LLM_MODEL",
        "OCTOG_LLM_API_KEY_ENV",
        "OCTOG_BOOT_ID",
        "OCTOG_DATA_DIR",
    ] {
        assert!(
            !names.contains(&forbidden),
            "{forbidden} forwarded: {written}"
        );
    }
    assert!(!written.contains("sk-test-secret-value"));
    assert!(!written.contains("fake-model"));
}

#[tokio::test]
async fn d10_ignored_files_other_than_target_stop_without_reset() {
    let repo = Repo::new();
    repo.write_anchor();
    let marker = repo.temp.path().join("marker");
    // An ignored file outside `target/` would be overwritten by the reset.
    let exclude = repo.checkout.join(".git").join("info").join("exclude");
    std::fs::write(&exclude, "*.secret\n").expect("exclude");
    std::fs::write(repo.checkout.join("app.secret"), "keep me").expect("secret");
    let (text, port) = setup(&repo, "foreign", &repo.candidate, "");
    drop(port);
    let outcome = supervise(&parse(&text), &repo.environment()).await;
    assert_eq!(
        reason(&outcome),
        StopReason::NotEligible(RollbackEligibility::IgnoredFilesPresent)
    );
    assert_eq!(outcome.exit_code, EXIT_NOT_ELIGIBLE);
    assert_eq!(repo.head(), repo.candidate, "no reset");
    assert!(!marker.exists(), "no rebuild");
    assert_eq!(
        std::fs::read_to_string(repo.checkout.join("app.secret")).unwrap(),
        "keep me"
    );
    // Without it the same run rolls back: `target/` alone does not block.
    std::fs::remove_file(repo.checkout.join("app.secret")).expect("secret");
    let (text, _) = setup(&repo, "foreign", &repo.candidate, "");
    let outcome = supervise(&parse(&text), &repo.environment()).await;
    assert_eq!(outcome.diagnostics.counters.rollbacks, 1);
    assert_eq!(repo.head(), repo.stable);
}

/// Delegates everything to the real adapter except the repository root Git reports.
struct RootElsewhere(CliGit);
type CliGit = octog_supervisor::adapters::git::CliGitCheckout;

impl GitCheckout for RootElsewhere {
    fn head(&self) -> Result<String, PortError> {
        self.0.head()
    }
    fn first_parent(&self) -> Result<Option<String>, PortError> {
        self.0.first_parent()
    }
    fn status(&self) -> Result<WorktreeStatus, PortError> {
        self.0.status()
    }
    fn toplevel(&self) -> Result<std::path::PathBuf, PortError> {
        Ok(self.0.toplevel()?.parent().expect("parent").to_path_buf())
    }
    fn reset_hard(&self, commit: &str) -> Result<(), PortError> {
        self.0.reset_hard(commit)
    }
}

#[tokio::test]
async fn d11_repository_root_outside_managed_root_is_refused_without_reset() {
    let repo = Repo::new();
    repo.write_anchor();
    let (text, port) = setup(&repo, "foreign", &repo.candidate, "");
    drop(port);
    let config = parse(&text);
    let env = repo.environment();
    let lookup = common::lookup(&env);
    let outcome = run::run(
        &config,
        &lookup as run::EnvLookup<'_>,
        &octog_supervisor::adapters::process::TokioProcessRunner,
        &octog_supervisor::adapters::probe::ReqwestProber::new().expect("prober"),
        &RootElsewhere(CliGit::new(&config.checkout)),
        &octog_supervisor::adapters::anchor::FileAnchorStore::new(&repo.data_dir),
        &octog_supervisor::adapters::clock::SystemClock,
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(
        reason(&outcome),
        StopReason::NotEligible(RollbackEligibility::RepositoryRootOutsideManagedRoot)
    );
    assert_eq!(outcome.exit_code, EXIT_NOT_ELIGIBLE);
    assert_eq!(repo.head(), repo.candidate, "no reset");
    assert_eq!(outcome.diagnostics.counters.rollbacks, 0);
}

#[tokio::test]
async fn redirect_answer_is_rejected_never_followed() {
    let repo = Repo::new();
    repo.write_anchor();
    let (text, port) = setup(&repo, "redirect", "", "");
    drop(port);
    let outcome = supervise(&parse(&text), &repo.environment()).await;
    assert_eq!(outcome.diagnostics.verdict, "RedirectRejected");
    assert_eq!(outcome.exit_code, EXIT_REDIRECT_REJECTED);
    assert_eq!(repo.head(), repo.candidate);
    assert_eq!(
        outcome
            .diagnostics
            .observed
            .as_ref()
            .and_then(|o| o.http_status),
        Some(302)
    );
}

#[tokio::test]
async fn timeout_terminates_the_child_and_never_rolls_back() {
    let repo = Repo::new();
    repo.write_anchor();
    let pidfile = repo.temp.path().join("pid");
    let (text, port) = setup(
        &repo,
        "healthy",
        &repo.candidate,
        &format!("--pidfile {} --delay-ms 30000", path(&pidfile)),
    );
    drop(port);
    let started = Instant::now();
    let outcome = supervise(&parse(&text), &repo.environment()).await;
    assert!(started.elapsed() < Duration::from_secs(15));
    assert_eq!(outcome.diagnostics.verdict, "UnhealthyTimeout");
    assert_eq!(outcome.exit_code, EXIT_UNHEALTHY_TIMEOUT);
    assert!(outcome.diagnostics.probe.requests >= 1);
    assert_eq!(repo.head(), repo.candidate);
    assert!(
        eventually(|| !process_alive(pid_from(&pidfile))),
        "child killed"
    );
}

#[tokio::test]
async fn healthy_first_start_exits_zero_and_leaves_the_child_running() {
    let repo = Repo::new();
    let pidfile = repo.temp.path().join("pid");
    let (text, port) = setup(
        &repo,
        "healthy",
        &repo.candidate,
        &format!("--pidfile {}", path(&pidfile)),
    );
    drop(port);
    let outcome = supervise(&parse(&text), &repo.environment()).await;
    assert_eq!(outcome.exit_code, EXIT_HEALTHY, "{:?}", outcome.diagnostics);
    assert_eq!(outcome.diagnostics.verdict, "Healthy");
    assert_eq!(outcome.diagnostics.counters, Default::default());
    let pid = pid_from(&pidfile);
    assert!(process_alive(pid), "a healthy child keeps running");
    kill_process(pid);
}

#[tokio::test]
async fn rebuild_failure_stops_after_the_reset_without_restart() {
    let repo = Repo::new();
    repo.write_anchor();
    let (bind, reserved) = common::reserved_port();
    let text = common::config_text(
        &repo,
        &bind,
        &child_command("foreign", &repo.candidate, &bind, ""),
        &format!(
            "{} fake-child rebuild-fail --marker {}",
            path(&common::fake_child_exe()),
            path(&repo.temp.path().join("marker"))
        ),
    );
    drop(reserved);
    let outcome = supervise(&parse(&text), &repo.environment()).await;
    assert_eq!(reason(&outcome), StopReason::RebuildFailed);
    assert_eq!(outcome.exit_code, run::EXIT_REBUILD_FAILED);
    assert_eq!(
        repo.head(),
        repo.stable,
        "the reset happened before the rebuild"
    );
    assert_eq!(outcome.diagnostics.counters.restarts, 0);
}

#[tokio::test]
async fn head_mismatch_or_dirty_worktree_refuse_without_reset() {
    let repo = Repo::new();
    repo.write_anchor();
    // A dirty worktree: E4 fails before anything else touches Git.
    std::fs::write(repo.checkout.join("app.txt"), "edited\n").expect("file");
    let (text, _) = setup(&repo, "foreign", &repo.candidate, "");
    let outcome = supervise(&parse(&text), &repo.environment()).await;
    assert_eq!(
        reason(&outcome),
        StopReason::NotEligible(RollbackEligibility::WorktreeDirty)
    );
    assert_eq!(repo.head(), repo.candidate);
    std::fs::write(repo.checkout.join("app.txt"), "candidate\n").expect("file");
    // `HEAD` moved past the anchored candidate: E2 fails.
    let later = repo.advance_head();
    let (text, port) = setup(&repo, "foreign", &later, "");
    drop(port);
    let outcome = supervise(&parse(&text), &repo.environment()).await;
    assert_eq!(
        reason(&outcome),
        StopReason::NotEligible(RollbackEligibility::HeadNotAnchorParent)
    );
    assert_eq!(repo.head(), later, "no reset");
    // `HEAD == anchor.commit`: already stable, nothing to roll back to.
    std::fs::write(repo.checkout.join("app.txt"), "candidate\n").expect("file");
    common::git(&repo.checkout, &["reset", "-q", "--hard", &repo.stable]);
    let (text, port) = setup(&repo, "foreign", &repo.stable, "");
    drop(port);
    let outcome = supervise(&parse(&text), &repo.environment()).await;
    assert_eq!(
        reason(&outcome),
        StopReason::NotEligible(RollbackEligibility::HeadNotAnchorParent)
    );
    assert_eq!(repo.head(), repo.stable);
}

#[tokio::test]
async fn malformed_anchor_is_refused_without_reset() {
    let repo = Repo::new();
    let anchor = repo.data_dir.join("supervisor").join("stable.json");
    std::fs::create_dir_all(anchor.parent().unwrap()).expect("dir");
    std::fs::write(&anchor, "{\"commit\":\"abc\"}").expect("anchor");
    let (text, port) = setup(&repo, "foreign", &repo.candidate, "");
    drop(port);
    let outcome = supervise(&parse(&text), &repo.environment()).await;
    assert_eq!(
        reason(&outcome),
        StopReason::NotEligible(RollbackEligibility::AnchorMalformed)
    );
    assert_eq!(repo.head(), repo.candidate);
    assert!(!Path::new(&anchor).with_extension("json.tmp").exists());
}

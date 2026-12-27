// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Shared fixtures of the D-tests: the fake child executable, a free port, a two-commit Git
//! repository under a managed root and a supervisor run over the real adapters.
//!
//! Every test file includes this module and uses a different subset, so unused items are fine.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use octog_supervisor::adapters::anchor::FileAnchorStore;
use octog_supervisor::adapters::clock::SystemClock;
use octog_supervisor::adapters::git::CliGitCheckout;
use octog_supervisor::adapters::probe::ReqwestProber;
use octog_supervisor::adapters::process::TokioProcessRunner;
use octog_supervisor::bootstrap::run::{self, EnvLookup, RunOutcome};
use octog_supervisor::contracts::AnchorStore;
use octog_supervisor::contracts::StableAnchor;
use octog_supervisor::domain::config::parse_config_yaml;
use octog_supervisor::domain::decision::SupervisorConfig;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

/// Path of the `fake-child` binary cargo built for this test. `fake-child` is a `[[bin]]`
/// target, so cargo resolves the path itself (`CARGO_BIN_EXE_fake-child`): no directory is
/// scanned for `fake_child-<hash>`, which was ambiguous — cargo emits one executable per
/// feature resolution, and neither modification time nor content tells them apart.
pub fn fake_child_exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_fake-child"))
}

/// A loopback port nobody listens on right now.
pub fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("loopback")
        .local_addr()
        .expect("address")
        .port()
}

/// A loopback listener on a port the kernel chose, plus its `bind` text. For a server the test
/// owns this replaces `free_port()` + rebind: between the two calls another test could take the
/// port, and the rebind then panics (`AddrInUse`).
pub async fn bind_ephemeral() -> (String, tokio::net::TcpListener) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback");
    let port = listener.local_addr().expect("address").port();
    (format!("127.0.0.1:{port}"), listener)
}

/// A `bind` for a test whose *child* listens, plus a listener that keeps the port until the
/// caller drops it right before `supervise`: with `free_port()` alone another test in the same
/// parallel run can take the port in between and the child reports `PortOccupied`.
pub fn reserved_port() -> (String, std::net::TcpListener) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("loopback");
    let port = listener.local_addr().expect("address").port();
    (format!("127.0.0.1:{port}"), listener)
}

/// A managed root with one checkout `octog` holding two commits: `stable` (S) and its child
/// `candidate` (C, `HEAD`). `target/` is ignored and present, which E4 allows.
pub struct Repo {
    /// Keeps the temporary directory alive.
    pub temp: TempDir,
    /// `managed_root`.
    pub root: PathBuf,
    /// `checkout`: the Git worktree.
    pub checkout: PathBuf,
    /// Data directory, outside the managed root.
    pub data_dir: PathBuf,
    /// S.
    pub stable: String,
    /// C.
    pub candidate: String,
}

impl Repo {
    /// Creates S and C.
    pub fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("managed");
        let data_dir = temp.path().join("data");
        let checkout = root.join("octog");
        std::fs::create_dir_all(&checkout).expect("checkout");
        git(&checkout, &["init", "-q"]);
        git(&checkout, &["config", "user.name", "test"]);
        git(&checkout, &["config", "user.email", "test@example.invalid"]);
        git(&checkout, &["config", "commit.gpgsign", "false"]);
        std::fs::write(checkout.join(".gitignore"), "/target/\n").expect("gitignore");
        std::fs::write(checkout.join("app.txt"), "stable\n").expect("file");
        commit(&checkout, "stable");
        let stable = head(&checkout);
        std::fs::write(checkout.join("app.txt"), "candidate\n").expect("file");
        commit(&checkout, "candidate");
        let candidate = head(&checkout);
        std::fs::create_dir_all(checkout.join("target").join("debug")).expect("target");
        std::fs::write(checkout.join("target").join("debug").join("keep"), "").expect("keep");
        Self {
            temp,
            root,
            checkout,
            data_dir,
            stable,
            candidate,
        }
    }

    /// Adds a third commit on top of C so that `HEAD^` is no longer S.
    pub fn advance_head(&self) -> String {
        std::fs::write(self.checkout.join("app.txt"), "later\n").expect("file");
        commit(&self.checkout, "later");
        head(&self.checkout)
    }

    /// `HEAD` of the checkout.
    pub fn head(&self) -> String {
        head(&self.checkout)
    }

    /// Writes `<data_dir>/supervisor/stable.json` with S and C.
    pub fn write_anchor(&self) {
        FileAnchorStore::new(&self.data_dir)
            .write(&StableAnchor {
                commit: self.stable.clone(),
                first_parent: self.candidate.clone(),
                recorded_at_millis: 1,
            })
            .expect("anchor");
    }

    /// The environment the Supervisor sees: `PATH` for git and the fake child, the data
    /// directory, and the toolchain and LLM variables D-09 checks against.
    pub fn environment(&self) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        for name in ["PATH", "HOME", "USERPROFILE", "SystemRoot", "TEMP", "TMP"] {
            if let Ok(value) = std::env::var(name) {
                env.insert(name.to_owned(), value);
            }
        }
        env.insert("OCTOG_DATA_DIR".to_owned(), path(&self.data_dir));
        for (name, value) in [
            ("CARGO_HOME", "/cargo-home"),
            ("RUSTUP_HOME", "/rustup-home"),
            ("OCTOG_LLM_BASE_URL", "http://127.0.0.1:9/v1"),
            ("OCTOG_LLM_MODEL", "fake-model"),
            ("OCTOG_LLM_API_KEY_ENV", "OPENAI_API_KEY"),
            ("OPENAI_API_KEY", "sk-test-secret-value"),
        ] {
            env.insert(name.to_owned(), value.to_owned());
        }
        env
    }
}

/// A single-quoted YAML scalar: the quoting keeps Windows paths and command lines literal, and a
/// quote inside the value is doubled as YAML requires.
fn yaml_scalar(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// The `supervisor` configuration document of a run.
pub fn config_text(repo: &Repo, bind: &str, child_command: &str, rebuild_command: &str) -> String {
    format!(
        concat!(
            "supervisor:\n",
            "  managed_root: {root}\n",
            "  checkout: {checkout}\n",
            "  child_command: {child_command}\n",
            "  bind: {bind}\n",
            "  rebuild_command: {rebuild_command}\n",
            "  child_env: {child_env}\n",
            "  rebuild_timeout_millis: 60000\n",
            "  probe:\n",
            "    deadline_millis: 4000\n",
            "    interval_millis: 100\n",
            "    request_timeout_millis: 500\n",
        ),
        root = yaml_scalar(&path(&repo.root)),
        checkout = yaml_scalar(&path(&repo.checkout)),
        child_command = yaml_scalar(child_command),
        bind = yaml_scalar(bind),
        rebuild_command = yaml_scalar(rebuild_command),
        // A subset of the default list plus the key variable named by `OCTOG_LLM_API_KEY_ENV`;
        // `SystemRoot` only exists in the Windows default list.
        child_env = yaml_scalar(if cfg!(windows) {
            "OCTOG_DATA_DIR OCTOG_SERVICE_BIND OCTOG_BOOT_ID PATH SystemRoot OPENAI_API_KEY"
        } else {
            "OCTOG_DATA_DIR OCTOG_SERVICE_BIND OCTOG_BOOT_ID PATH OPENAI_API_KEY"
        }),
    )
}

/// Parses the document the way the binary does.
pub fn parse(text: &str) -> SupervisorConfig {
    SupervisorConfig::from_pairs(&parse_config_yaml(text).expect("config document"))
        .expect("config")
}

/// A lookup over a map.
pub fn lookup(env: &BTreeMap<String, String>) -> impl Fn(&str) -> Option<String> + '_ {
    move |name| env.get(name).cloned()
}

/// Runs the supervisor over the real adapters with the given configuration and environment.
pub async fn supervise(config: &SupervisorConfig, env: &BTreeMap<String, String>) -> RunOutcome {
    supervise_with(config, env, &CancellationToken::new()).await
}

/// Like [`supervise`], with a cancellation token the test controls.
pub async fn supervise_with(
    config: &SupervisorConfig,
    env: &BTreeMap<String, String>,
    cancel: &CancellationToken,
) -> RunOutcome {
    let lookup = lookup(env);
    run::run(
        config,
        &lookup as EnvLookup<'_>,
        &TokioProcessRunner,
        &ReqwestProber::new().expect("prober"),
        &CliGitCheckout::new(&config.checkout),
        &FileAnchorStore::new(&PathBuf::from(&env["OCTOG_DATA_DIR"])),
        &SystemClock,
        cancel,
    )
    .await
}

/// `true` while a process with this pid exists.
pub fn process_alive(pid: u32) -> bool {
    #[cfg(windows)]
    let output = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .output();
    #[cfg(unix)]
    let output = Command::new("kill").args(["-0", &pid.to_string()]).output();
    let output = output.expect("process query");
    #[cfg(windows)]
    {
        let text = String::from_utf8_lossy(&output.stdout);
        output.status.success() && text.contains(&format!("\"{pid}\""))
    }
    #[cfg(unix)]
    {
        output.status.success()
    }
}

/// Wait for the child to publish its pid before signalling it.
pub async fn wait_for_file(path: &Path) -> Vec<u8> {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match std::fs::read(path) {
            Ok(bytes) if !bytes.is_empty() => return bytes,
            _ if Instant::now() >= deadline => panic!("{} was never written", path.display()),
            _ => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
}

/// The pid a fake child wrote to its pid file.
pub fn pid_from(path: &Path) -> u32 {
    std::fs::read_to_string(path)
        .expect("pid file")
        .trim()
        .parse()
        .expect("pid")
}

/// Ends a process the test no longer needs (a healthy child the Supervisor detached).
pub fn kill_process(pid: u32) {
    #[cfg(windows)]
    let mut command = Command::new("taskkill");
    #[cfg(windows)]
    command.args(["/T", "/F", "/PID", &pid.to_string()]);
    #[cfg(unix)]
    let mut command = Command::new("kill");
    #[cfg(unix)]
    command.args(["-KILL", &pid.to_string()]);
    let _ = command.output();
}

/// The child command of a scenario.
pub fn child_command(scenario: &str, argument: &str, bind: &str, extra: &str) -> String {
    format!(
        "{} fake-child {scenario} {argument} --bind {bind} {extra}",
        path(&fake_child_exe())
    )
}

/// The rebuild command writing `marker`.
pub fn rebuild_command(marker: &Path) -> String {
    format!(
        "{} fake-child rebuild --marker {}",
        path(&fake_child_exe()),
        path(marker)
    )
}

/// Waits until the predicate holds or the bound passes; returns the final answer.
pub fn eventually(mut predicate: impl FnMut() -> bool) -> bool {
    for _ in 0..50 {
        if predicate() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    predicate()
}

pub fn path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub fn head(checkout: &Path) -> String {
    git(checkout, &["rev-parse", "HEAD"]).trim().to_owned()
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("git");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn commit(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
}

#[cfg(test)]
mod tests {
    #[test]
    fn fake_child_path_is_resolved_by_cargo_and_runs() {
        let exe = super::fake_child_exe();
        assert!(exe.is_file(), "{}", exe.display());
        let output = std::process::Command::new(&exe)
            .output()
            .expect("run the fake child");
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).trim(),
            "usage: fake-child <scenario> [<arg>] [options]"
        );
    }
}

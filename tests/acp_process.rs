// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! ACP process behaviour that can be proven without a real agent (spec §5, §17.2).
//!
//! These tests launch real child processes and run the real protocol stack, but the "agent" is a
//! shell script. That is enough to pin the properties this change is responsible for: a child that
//! dies is reported with its exit status and the size of its stderr (never the text), a silent
//! child produces a timeout instead of a hang, and the child sees only the allowlisted environment.
//! A happy-path conversation with a real ACP agent is **not** covered here.

#![cfg(unix)]

use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use tempfile::TempDir;

use octog::adapters::engines::acp::AcpEngine;
use octog::adapters::engines::acp::config::AcpEngineConfig;
use octog::contracts::errors::AgentError;
use octog::contracts::errors::PermissionError;
use octog::contracts::models::Track;
use octog::contracts::permissions::{PermissionDecision, PermissionRequest};
use octog::contracts::ports::{ExecutionEnginePort, PermissionHandler, SessionOptions};

#[derive(Debug)]
struct DenyEverything;

#[async_trait]
impl PermissionHandler for DenyEverything {
    async fn decide(
        &self,
        _request: &PermissionRequest,
    ) -> Result<PermissionDecision, PermissionError> {
        Ok(PermissionDecision::Deny {
            reason: "tests do not allow tool calls".to_string(),
        })
    }
}

fn engine(dir: &Path, script: &str, handshake: Duration) -> AcpEngine {
    let config = AcpEngineConfig::new("sh", dir)
        .args(["-c", script])
        .handshake_timeout(handshake)
        // Keep teardown bounded so a timeout test does not spend the default grace twice.
        .shutdown_grace(Duration::from_millis(150));
    AcpEngine::new("acp:test", config, std::sync::Arc::new(DenyEverything))
        .expect("configuration is valid")
}

fn options(dir: &Path) -> SessionOptions {
    SessionOptions {
        track: Track::Task,
        workdir: dir.display().to_string(),
        ..SessionOptions::default()
    }
}

/// Runs `create_session` and returns its error, without requiring the session type to be `Debug`.
async fn create_session_error(engine: &AcpEngine, options: SessionOptions) -> AgentError {
    match engine.create_session(options).await {
        Ok(_) => panic!("the fake agent cannot provide a session"),
        Err(error) => error,
    }
}

#[tokio::test]
async fn an_agent_that_exits_immediately_reports_its_status_and_stderr_size() {
    let dir = TempDir::new().expect("temporary directory");
    let engine = engine(
        dir.path(),
        "echo 'boom: credentials missing' >&2; exit 7",
        Duration::from_secs(10),
    );

    let error = create_session_error(&engine, options(dir.path())).await;
    let message = error.to_string();

    assert!(
        !message.contains("boom: credentials missing"),
        "the agent's stderr text must not reach the caller: {message}"
    );
    assert!(
        message.contains("[withheld: 26 bytes]"),
        "the size of the stderr must be reported: {message}"
    );
    assert!(
        message.contains('7'),
        "the exit status must be reported: {message}"
    );
    assert!(
        matches!(error, AgentError::Engine(_)),
        "a dead agent is an engine failure, not a protocol one"
    );
}

#[tokio::test]
async fn a_silent_agent_times_out_instead_of_hanging() {
    let dir = TempDir::new().expect("temporary directory");
    // Stays alive and never answers: the handshake can only end by timing out. `sleep` is used
    // instead of a redirection because `> /dev/null` would close fd 1 and look like an early exit.
    let engine = engine(dir.path(), "exec sleep 60", Duration::from_millis(150));

    let started = std::time::Instant::now();
    let error = create_session_error(&engine, options(dir.path())).await;

    assert_eq!(error, AgentError::Timeout { millis: 150 });
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the timeout must be enforced, not advisory"
    );
}

#[tokio::test]
async fn a_handshake_timeout_stops_the_child_process() {
    let dir = TempDir::new().expect("temporary directory");
    let engine = engine(dir.path(), "exec sleep 60", Duration::from_millis(150));

    let error = create_session_error(&engine, options(dir.path())).await;

    assert_eq!(error, AgentError::Timeout { millis: 150 });
    engine.health_check().await.expect("the child is stopped");
}

#[tokio::test]
async fn the_agent_sees_only_the_allowlisted_environment() {
    let dir = TempDir::new().expect("temporary directory");
    // The environment is read from a file in the workdir, the child's working directory. The
    // startup error used to carry it, back when the error quoted the agent's stderr.
    let engine = engine(
        dir.path(),
        "env > .agent-environment; exit 3",
        Duration::from_secs(10),
    );

    let error = create_session_error(&engine, options(dir.path())).await;
    assert!(
        matches!(error, AgentError::Engine(_)),
        "the agent exits before the handshake: {error}"
    );
    let environment = std::fs::read_to_string(dir.path().join(".agent-environment"))
        .expect("the agent wrote its environment");

    let profile = dir.path().join("agents").join("test").join("home");
    assert!(
        environment.contains(&format!("HOME={}", profile.display())),
        "HOME must point at the isolated profile: {environment}"
    );
    assert!(
        environment.contains(&format!(
            "XDG_CONFIG_HOME={}",
            profile.join("config").display()
        )),
        "the XDG directories must be redirected too: {environment}"
    );
    assert!(
        !environment.contains("CARGO_MANIFEST_DIR="),
        "a variable outside the allowlist must not be inherited: {environment}"
    );
}

#[tokio::test]
async fn a_relative_workdir_is_rejected_before_any_process_starts() {
    let dir = TempDir::new().expect("temporary directory");
    let engine = engine(dir.path(), "exit 0", Duration::from_secs(10));
    let options = SessionOptions {
        workdir: "relative/path".to_string(),
        ..SessionOptions::default()
    };

    let error = create_session_error(&engine, options).await;

    assert!(
        error.to_string().contains("workdir must be absolute"),
        "unexpected error: {error}"
    );
}

#[tokio::test]
async fn health_check_reports_a_missing_executable() {
    let dir = TempDir::new().expect("temporary directory");
    let config = AcpEngineConfig::new("octog-no-such-agent-binary", dir.path());
    let engine =
        AcpEngine::new("acp:test", config, std::sync::Arc::new(DenyEverything)).expect("valid");

    let error = engine
        .health_check()
        .await
        .expect_err("a missing executable is unhealthy");

    assert!(
        error.to_string().contains("not an executable file on PATH"),
        "unexpected error: {error}"
    );
}

#[tokio::test]
async fn health_check_accepts_a_resolvable_command() {
    let dir = TempDir::new().expect("temporary directory");
    let engine = engine(dir.path(), "exit 0", Duration::from_secs(10));

    engine.health_check().await.expect("sh is on PATH");
}

#[tokio::test]
async fn a_missing_released_variable_is_a_startup_error() {
    let dir = TempDir::new().expect("temporary directory");
    let config = AcpEngineConfig::new("sh", dir.path()).env("OCTOG_TEST_NOT_SET_ANYWHERE");
    let engine = AcpEngine::new("acp:test", config, std::sync::Arc::new(DenyEverything))
        .expect("validation accepts a syntactically valid name");

    let error = create_session_error(&engine, options(dir.path())).await;

    assert!(
        error
            .to_string()
            .contains("OCTOG_TEST_NOT_SET_ANYWHERE` is not set"),
        "unexpected error: {error}"
    );
}

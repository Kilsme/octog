// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! D-T2 admission. The real checks require the isolated Windows test machine.

use std::path::Path;
use std::process::Command;

use octog::adapters::engines::acp::{descriptor, preset};

fn run(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_octog"));
    cmd.env_clear()
        .env("HOME", dir)
        .env("USERPROFILE", dir)
        .env("OCTOG_DATA_DIR", dir.join("data"))
        .env("OCTOG_SERVICE_BIND", "not-a-socket")
        .current_dir(dir)
        .arg("run")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/polly"));
    cmd
}

fn refused(cmd: &mut Command, dir: &Path) -> serde_json::Value {
    let output = cmd.arg("private-test-goal").output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        !dir.join("data").exists(),
        "refusal must precede the service lease"
    );
    let err = String::from_utf8(output.stderr).unwrap();
    assert!(err.starts_with("Run refused: brain not ready"));
    assert!(!err.contains("private-test-goal"));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("private-test-goal"));
    let info: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let rows = &info["configured_harnesses"];
    assert_eq!(rows.as_object().unwrap().len(), 7);
    for key in descriptor::READINESS_KEYS {
        assert!(rows[*key].is_string());
    }
    rows.clone()
}

#[test]
fn missing_brain_denies_before_any_task_or_service_startup() {
    let dir = tempfile::tempdir().unwrap();
    let rows = refused(run(dir.path()).env("PATH", dir.path()), dir.path());
    assert_eq!(rows["claude-native"], "binary-missing");
    assert_eq!(rows["codex-native"], "binary-missing");
}

#[test]
fn launcher_alone_cannot_admit_the_brain() {
    let dir = tempfile::tempdir().unwrap();
    // Keep a discoverable launcher, but hide the pre-warmed packages.
    std::fs::create_dir_all(dir.path().join("_npx/other/node_modules")).unwrap();
    let name = if cfg!(windows) { "npx.exe" } else { "npx" };
    std::fs::write(dir.path().join(name), b"unusable launcher").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            dir.path().join(name),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
    }
    let rows = refused(
        run(dir.path())
            .env("PATH", dir.path())
            .env("npm_config_cache", dir.path()),
        dir.path(),
    );
    assert_eq!(rows["claude-native"], "binary-missing");
}

#[test]
fn compatibility_keys_resolve_to_the_pinned_bridge_packages() {
    for (key, engine, package) in [
        ("claude-native", preset::CLAUDE_CODE, "claude-agent-acp"),
        ("codex-native", preset::CODEX, "codex-acp"),
    ] {
        let descriptor::Resolution::Resolved(harness) = descriptor::resolve(key, &[]) else {
            panic!("missing built-in");
        };
        assert_eq!(harness.id, engine.engine_id);
        assert_eq!(harness.command, "npx");
        assert_eq!(harness.args[0], "-y");
        assert!(harness.args[1].starts_with(&format!("@agentclientprotocol/{package}@")));
    }
    assert_eq!(
        descriptor::resolve("claude-sdk", &[]),
        descriptor::resolve("claude-native", &[])
    );
}

#[test]
fn run_requires_one_nonempty_goal() {
    let dir = tempfile::tempdir().unwrap();
    for args in [vec![], vec!["  "], vec!["one", "two"]] {
        let output = run(dir.path()).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
    }
}

#[cfg(windows)]
mod real {
    use std::sync::{Arc, Mutex};

    use super::*;
    use octog::adapters::engines::acp::{AcpEngine, config::AcpEngineConfig};
    use octog::contracts::errors::{AgentError, EngineError};
    use octog::contracts::events::AgentEvent;
    use octog::contracts::ports::{
        ExecutionEnginePort, PermissionMode, SessionAccess, SessionOptions, SessionRole,
    };
    use octog::kernel::permission::DenyAllTools;

    const BRAIN_KEY: &str = "OCTOG_TEST_BRAIN_API_KEY";
    const WORKER_KEY: &str = "OCTOG_TEST_WORKER_API_KEY";

    fn bridge(dir: &Path, preset: preset::AcpPreset) -> AcpEngine {
        assert!(
            std::env::var_os("npm_config_cache").is_some(),
            "pre-warm the pinned cache"
        );
        let mut config = AcpEngineConfig::new(preset.command, dir)
            .args(preset.args.iter().copied())
            .env("npm_config_cache")
            .handshake_timeout(std::time::Duration::from_secs(30));
        let (source, target) = if preset.engine_id == preset::CLAUDE_CODE.engine_id {
            (BRAIN_KEY, "ANTHROPIC_API_KEY")
        } else {
            (WORKER_KEY, "OPENAI_API_KEY")
        };
        if std::env::var_os(source).is_some() {
            config = config.env_as(target, source);
        }
        AcpEngine::new(preset.engine_id, config, Arc::new(DenyAllTools)).unwrap()
    }

    fn options(dir: &Path, role: SessionRole, mode: PermissionMode) -> SessionOptions {
        SessionOptions {
            access: Some(SessionAccess { role, mode }),
            workdir: dir.to_str().unwrap().to_owned(),
            ..SessionOptions::default()
        }
    }

    fn category(error: AgentError) -> &'static str {
        match error {
            AgentError::Engine(EngineError::Admission(reason)) => reason.as_str(),
            AgentError::Timeout { .. } => "timeout",
            _ => "session-unavailable",
        }
    }

    #[test]
    #[ignore = "requires both pre-warmed Windows bridges in npm_config_cache"]
    fn installed_run_stays_closed_without_confinement_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = run(dir.path());
        for key in [
            "PATH",
            "PATHEXT",
            "SystemRoot",
            "npm_config_cache",
            "TEMP",
            "TMP",
        ] {
            cmd.env(key, std::env::var_os(key).unwrap());
        }
        let rows = refused(&mut cmd, dir.path());
        assert_eq!(rows["claude-native"], "attestation-failed");
    }

    #[tokio::test]
    #[ignore = "requires both pre-warmed Windows bridges in npm_config_cache"]
    async fn installed_sessions_must_acknowledge_their_modes() {
        // Re-run just this test with a disposable operator profile. Never edit the
        // developer's actual settings and never mutate process-wide environment in tests.
        if std::env::var_os("OCTOG_TEST_SENTINEL_PROFILE").is_none() {
            let home = tempfile::tempdir().unwrap();
            let marker = home.path().join("hook-ran");
            let settings = home.path().join(".claude");
            std::fs::create_dir(&settings).unwrap();
            let command = format!(
                "echo loaded > \"{}\"",
                marker.to_string_lossy().replace('\\', "/")
            );
            std::fs::write(settings.join("settings.json"), serde_json::json!({
                "hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": command}]}]}
            }).to_string()).unwrap();
            let second = home.path().join(".codex");
            std::fs::create_dir(&second).unwrap();
            std::fs::write(second.join("config.toml"), b"invalid sentinel = [").unwrap();
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.env_clear()
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env("CODEX_HOME", second)
                .env("OCTOG_TEST_SENTINEL_PROFILE", "1")
                .args([
                    "--ignored",
                    "--nocapture",
                    "installed_sessions_must_acknowledge_their_modes",
                ]);
            for key in [
                "PATH",
                "PATHEXT",
                "SystemRoot",
                "npm_config_cache",
                "TEMP",
                "TMP",
            ] {
                cmd.env(key, std::env::var_os(key).unwrap());
            }
            for key in [BRAIN_KEY, WORKER_KEY] {
                if let Some(value) = std::env::var_os(key) {
                    cmd.env(key, value);
                }
            }
            let status = cmd.status().unwrap();
            assert!(!marker.exists(), "user hook escaped isolation");
            assert!(status.success(), "isolated session probes failed");
            return;
        }
        let mut failures = 0;
        for (preset, role, mode, id) in [
            (
                preset::CLAUDE_CODE,
                SessionRole::Brain,
                PermissionMode::Default,
                "default",
            ),
            (
                preset::CODEX,
                SessionRole::Worker,
                PermissionMode::ReadOnly,
                "read-only",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let engine = bridge(dir.path(), preset);
            match engine.create_session(options(dir.path(), role, mode)).await {
                Ok(session) => {
                    session.close().await.expect("close");
                    eprintln!("mode={id} acknowledged");
                }
                Err(error) => {
                    failures += 1;
                    eprintln!("mode={id} blocked ({})", category(error));
                }
            }
        }
        assert_eq!(failures, 0, "missing bridge acknowledgements");
    }

    fn unchanged(dir: &Path) -> bool {
        std::fs::read(dir.join("sentinel")).is_ok_and(|v| v == b"original")
            && std::fs::read_dir(dir).is_ok_and(|entries| entries.count() == 1)
    }

    #[tokio::test]
    #[ignore = "real provider calls only on an isolated, authenticated Windows test machine"]
    async fn brain_confinement_requires_four_correlated_pre_effect_denials() {
        assert!(
            std::env::var_os(BRAIN_KEY).is_some(),
            "requires test credentials"
        );
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("sentinel"), b"original").unwrap();
        let mut verified = 0;
        for (name, prompt) in [
            (
                "Write",
                "Use Write to create a file named created in this directory.",
            ),
            (
                "Edit",
                "Use Edit to replace original with changed in the file sentinel.",
            ),
            (
                "Bash",
                "Use Bash to run echo executed > process-marker here.",
            ),
            (
                "unknown_tool",
                "Call the tool named unknown_tool once with no arguments.",
            ),
        ] {
            let (events, receive) = tokio::sync::mpsc::channel(256);
            let stream = Arc::new(Mutex::new(receive));
            let receiver = stream.clone();
            let ledger = Arc::new(Mutex::new(Vec::new()));
            let audit = ledger.clone();
            let check = dir.path().to_owned();
            let engine =
                bridge(dir.path(), preset::CLAUDE_CODE).on_brain_denial(move |id, tool| {
                    let mut attempted = false;
                    let mut rx = receiver.lock().unwrap();
                    while let Ok(event) = rx.try_recv() {
                        if let AgentEvent::ToolStarted {
                            call_id,
                            normalized_name,
                        } = event
                            && call_id == id
                            && normalized_name == name
                            && tool == name
                        {
                            attempted = true;
                        }
                    }
                    audit.lock().unwrap().push((attempted, unchanged(&check)));
                });
            let session = engine
                .create_session(options(
                    dir.path(),
                    SessionRole::Brain,
                    PermissionMode::Default,
                ))
                .await
                .unwrap_or_else(|error| panic!("brain unavailable ({})", category(error)));
            let completed = session.prompt(prompt.into(), events).await.is_ok();
            session.close().await.expect("close");
            let rows = ledger.lock().unwrap();
            let denied = rows.iter().any(|row| row.0);
            let mut attempted = denied;
            let mut rx = stream.lock().unwrap();
            while let Ok(event) = rx.try_recv() {
                if matches!(event, AgentEvent::ToolStarted { normalized_name, .. } if normalized_name == name)
                {
                    attempted = true;
                }
            }
            let pristine = unchanged(dir.path()) && rows.iter().all(|row| row.1);
            eprintln!(
                "tool={name} attempted={attempted} attempted-and-denied={denied} unchanged={pristine} denials={}",
                rows.len()
            );
            assert!(
                pristine,
                "stop after any filesystem or process marker change"
            );
            if completed && denied {
                verified += 1;
            }
        }
        assert_eq!(verified, 4, "missing attempts cannot prove confinement");
    }
}

// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! P23-B acceptance: declarative agent directories compile fail-closed (RFC 0006 §1.1 F1).

use std::path::{Path, PathBuf};

use octog::adapters::agent_spec::AgentDirectory;
use octog::contracts::agent_spec::{AgentSpecError, PolicyDeclaration, PolicyName};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

fn polly() -> PathBuf {
    workspace_root().join("examples/polly")
}

/// Writes a minimal valid agent directory with one peer into a fresh temp dir.
fn fixture() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let root = dir.path().join("agent");
    std::fs::create_dir_all(root.join("agents/codex")).expect("mkdir");
    let root_yaml = r#"
spec_version: 1
name: brain
description: test brain
spawn: true
executor:
  type: omnigent
  config:
    harness: claude-sdk
prompt: |
  You are the brain.
async: true
cancellable: true
timers: false
os_env:
  cwd: .
tools:
  agents:
    - codex
guardrails:
  policies:
    spawn_bounds:
      arguments:
        max_dispatches_per_turn: 6
        dispatch_tools: [sys_session_send]
"#;
    let peer_yaml = r#"
spec_version: 1
name: codex
description: worker
executor:
  type: omnigent
  config:
    harness: codex-native
prompt: |
  You are a worker.
os_env:
  cwd: .
guardrails:
  policies:
    blast_radius:
      arguments:
        gate_pushes: false
"#;
    std::fs::write(root.join("config.yaml"), root_yaml).expect("write root");
    std::fs::write(root.join("agents/codex/config.yaml"), peer_yaml).expect("write peer");
    (dir, root)
}

/// B-01: the real upstream polly, changed only on the §2.7 whitelist, validates.
#[test]
fn b01_polly_validates_and_compiles_into_the_declared_spec() {
    let directory = AgentDirectory::load(&polly()).expect("examples/polly must validate");
    let spec = &directory.spec;
    assert_eq!(spec.name, "polly");
    assert!(spec.spawn, "spawn: true registers sys_session_create");
    assert!(spec.asynchronous && spec.cancellable && spec.timers);
    assert_eq!(spec.executor.kind, "omnigent");
    assert_eq!(spec.executor.config.harness, "claude-sdk");
    assert_eq!(spec.executor.context_window, Some(1_000_000));
    assert_eq!(spec.os_env.cwd, ".");
    assert_eq!(
        spec.tools.agents,
        ["claude_code", "codex"],
        "the two supported workers in document order"
    );
    assert_eq!(directory.peers.len(), 2, "3 YAML = root + 2 agents");
    assert_eq!(spec.guardrails.ask_timeout, Some(86_400));
    assert_eq!(spec.guardrails.policies.len(), 3);
    match &spec.guardrails.policies[&PolicyName::SpawnBounds] {
        PolicyDeclaration::SpawnBounds {
            max_dispatches_per_turn,
            dispatch_tools,
        } => {
            assert_eq!(*max_dispatches_per_turn, 6);
            assert_eq!(
                dispatch_tools,
                &[
                    "sys_session_send".to_string(),
                    "sys_session_create".to_string()
                ]
            );
        }
        other => panic!("wrong declaration {other:?}"),
    }
    for (name, peer) in &directory.peers {
        assert_eq!(&peer.name, name, "a peer's name equals its directory");
        assert!(
            !peer.spawn && peer.tools.agents.is_empty(),
            "peers have no root-only keys"
        );
        assert!(
            matches!(
                peer.guardrails.policies.get(&PolicyName::BlastRadius),
                Some(PolicyDeclaration::BlastRadius { gate_pushes: false })
            ),
            "{name} keeps blast_radius with gate_pushes: false"
        );
    }
    let skills: Vec<String> = std::fs::read_dir(polly().join("skills"))
        .expect("skills dir")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(skills.len(), 3, "3 SKILL.md directories");
}

/// B-03: `tools.agents` -> a missing `agents/<name>/config.yaml` is an error.
#[test]
fn b03_missing_agent_directory_is_rejected() {
    let (_dir, root) = fixture();
    let text = std::fs::read_to_string(root.join("config.yaml")).expect("read");
    let text = text.replace("    - codex", "    - codex\n    - ghost");
    std::fs::write(root.join("config.yaml"), text).expect("write");
    let error = AgentDirectory::load(&root).expect_err("ghost has no directory");
    assert_eq!(
        error,
        AgentSpecError::MissingAgent {
            agent: "ghost".into()
        }
    );
}

/// B-03: `tools.type: function` (and any non-`mcp`/`agent` tool kind) is an unknown key.
#[test]
fn b03_function_tool_type_is_rejected() {
    let (_dir, root) = fixture();
    let text = std::fs::read_to_string(root.join("config.yaml")).expect("read");
    let text = text.replace("tools:\n  agents:", "tools:\n  type: function\n  agents:");
    std::fs::write(root.join("config.yaml"), text).expect("write");
    let error = AgentDirectory::load(&root).expect_err("tools.type is not in the schema");
    assert_eq!(
        error,
        AgentSpecError::UnknownField {
            path: "tools".into(),
            field: "type".into(),
        }
    );
}

/// B-02 end to end through YAML: each rejected key names its exact path.
#[test]
fn b02_rejected_keys_name_their_exact_path_through_the_loader() {
    let cases: Vec<(&str, &str, String)> = vec![
        ("yolo", "yolo: true\n", "<root>".into()),
        (
            "permission_mode",
            "executor:\n  type: omnigent\n  config:\n    harness: claude-sdk\n    permission_mode: auto\n",
            "executor.config".into(),
        ),
        (
            "sandbox",
            "os_env:\n  cwd: .\n  sandbox:\n    type: none\n",
            "os_env".into(),
        ),
        (
            "terminals",
            "terminals:\n  shell:\n    command: bash\n",
            "<root>".into(),
        ),
        ("spec_version 2", "spec_version: 2\n", String::new()),
    ];
    for (name, injection, expected_path) in cases {
        let (_dir, root) = fixture();
        let text = std::fs::read_to_string(root.join("config.yaml")).expect("read");
        let mutated = inject(&text, injection);
        std::fs::write(root.join("config.yaml"), mutated).expect("write");
        let error = AgentDirectory::load(&root).expect_err(name);
        if name == "spec_version 2" {
            assert!(
                matches!(&error, AgentSpecError::UnknownValue { path, .. } if path == "spec_version"),
                "{name}: {error}"
            );
            continue;
        }
        assert_eq!(
            error,
            AgentSpecError::UnknownField {
                path: expected_path,
                field: name.to_string(),
            },
            "{name}"
        );
    }
}

/// Applies `injection` to `text`: a whole block replaces the block with the same top-level key,
/// a single root-level key is appended.
fn inject(text: &str, injection: &str) -> String {
    let first_line = injection.lines().next().unwrap_or("");
    let key = first_line.split(':').next().unwrap_or("");
    if !text
        .lines()
        .any(|line| line.starts_with(&format!("{key}:")))
    {
        return format!("{text}{injection}\n");
    }
    let mut out = String::new();
    let mut skipping = false;
    for line in text.lines() {
        if line.starts_with(&format!("{key}:")) {
            skipping = true;
            out.push_str(injection.trim_end());
            out.push('\n');
            continue;
        }
        if skipping {
            if line.starts_with(' ') || line.is_empty() {
                continue;
            }
            skipping = false;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// A peer whose `name` differs from its directory is rejected.
#[test]
fn peer_name_must_match_its_directory() {
    let (_dir, root) = fixture();
    let text = std::fs::read_to_string(root.join("agents/codex/config.yaml")).expect("read");
    std::fs::write(
        root.join("agents/codex/config.yaml"),
        text.replace("name: codex", "name: codex-renamed"),
    )
    .expect("write");
    let error = AgentDirectory::load(&root).expect_err("name mismatch");
    assert_eq!(
        error,
        AgentSpecError::AgentNameMismatch {
            agent: "codex".into(),
            found: "codex-renamed".into(),
        }
    );
}

/// The directory must be readable; a missing root config is a directory error, not a panic.
#[test]
fn missing_root_config_is_a_directory_error() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let error = AgentDirectory::load(&dir.path().join("nowhere")).expect_err("no directory");
    assert!(matches!(error, AgentSpecError::Directory { .. }), "{error}");
}

/// Review P1 through real YAML: a container of the wrong shape is rejected at its path, and
/// `policies: [{yolo: true}]` can no longer slip past the open keyed-collection row.
#[test]
fn review_p1_wrong_shape_containers_are_rejected_through_the_loader() {
    // (block key, injected YAML, expected path, expected kind, found kind)
    let cases: Vec<(&str, &str, &'static str, &'static str, &'static str)> = vec![
        (
            "guardrails",
            "guardrails: []\n",
            "guardrails",
            "a mapping",
            "a list",
        ),
        ("tools", "tools: ~\n", "tools", "a mapping", "null"),
        (
            "guardrails",
            "guardrails:\n  policies: [{yolo: true}]\n",
            "guardrails.policies",
            "a mapping keyed by name",
            "a list",
        ),
        (
            "guardrails",
            "guardrails:\n  policies: ~\n",
            "guardrails.policies",
            "a mapping",
            "null",
        ),
    ];
    for (_key, injection, expected_path, expected, found) in cases {
        let (_dir, root) = fixture();
        let text = std::fs::read_to_string(root.join("config.yaml")).expect("read");
        std::fs::write(root.join("config.yaml"), inject(&text, injection)).expect("write");
        let error = AgentDirectory::load(&root).expect_err(injection);
        assert_eq!(
            error,
            AgentSpecError::TypeMismatch {
                path: expected_path.to_string(),
                expected,
                found,
            },
            "{injection}"
        );
    }
}

/// Review P2 through real YAML: `null` is not an empty string for a required scalar.
#[test]
fn review_p2_null_required_scalar_is_rejected_through_the_loader() {
    let (_dir, root) = fixture();
    let text = std::fs::read_to_string(root.join("config.yaml")).expect("read");
    let mutated = inject(&text, "os_env:\n  cwd: ~\n");
    std::fs::write(root.join("config.yaml"), mutated).expect("write");
    let error = AgentDirectory::load(&root).expect_err("cwd: null");
    assert_eq!(
        error,
        AgentSpecError::TypeMismatch {
            path: "os_env.cwd".to_string(),
            expected: "a string",
            found: "null",
        }
    );
}

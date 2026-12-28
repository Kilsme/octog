// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! D-T2 admission. The legacy four-control Windows check is observational:
//! it neither publishes evidence nor covers the complete effective inventory.

use std::path::Path;
use std::process::Command;

use octog::adapters::engines::acp::{descriptor, preset};
use octog::contracts::events::AgentEvent;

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

fn refused(cmd: &mut Command, dir: &Path, reason: &str) -> serde_json::Value {
    let rows = refused_run(cmd, reason);
    assert!(
        !dir.join("data").exists(),
        "refusal must precede the service lease"
    );
    rows
}

fn refused_run(cmd: &mut Command, reason: &str) -> serde_json::Value {
    let output = cmd.arg("private-test-goal").output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let err = String::from_utf8(output.stderr).unwrap();
    assert_eq!(
        err.trim(),
        format!(
            "Run refused: brain not ready ({}, {reason})",
            preset::CLAUDE_CODE.engine_id
        )
    );
    assert!(!err.contains("private-test-goal"));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("private-test-goal"));
    let info: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(info["brain_readiness"], false);
    let configured = info["configured_harnesses"].as_object().unwrap();
    assert_eq!(configured.len(), 2);
    assert!(configured.contains_key("claude-native"));
    assert!(configured.contains_key("codex-native"));
    assert!(configured.values().all(|value| value.is_string()));
    let rows = &info["declared_package_harnesses"];
    assert_eq!(rows.as_object().unwrap().len(), 2);
    for key in descriptor::READINESS_KEYS {
        assert!(rows[*key].is_string());
        assert_ne!(
            rows[*key], "attestation-failed",
            "brain failure leaked into a worker row"
        );
    }
    rows.clone()
}

#[test]
fn cached_brain_refuses_unverified_evidence_before_launch() {
    use octog::adapters::engines::acp::readiness::BridgeArtifact;
    use octog::adapters::storage::readiness::bridge_component;
    use octog::contracts::readiness::PROBE_SUITE_VERSION;
    use octog::kernel::json_digest::{canonical_json, canonical_sha256};
    use serde_json::json;
    use std::fs;

    // A discoverable launcher that cannot complete a handshake distinguishes
    // evidence refusal from an attempt to start an unverified bridge.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let modules = root.join("_npx/test/node_modules");
    let package = modules.join("@agentclientprotocol/claude-agent-acp");
    fs::create_dir_all(&package).unwrap();
    fs::create_dir_all(modules.join(".bin")).unwrap();
    fs::write(
        package.join("package.json"),
        br#"{"name":"@agentclientprotocol/claude-agent-acp","version":"0.117.1","bin":"index.js"}"#,
    )
    .unwrap();
    fs::write(package.join("index.js"), b"must never run").unwrap();
    for file in [
        root.join("npx"),
        root.join("node"),
        modules.join(".bin/claude-agent-acp"),
    ] {
        let file = if cfg!(windows) {
            file.with_extension("exe")
        } else {
            file
        };
        fs::write(&file, b"must never run").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(file, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    let launch = || {
        let mut command = run(root);
        command.env("PATH", root).env("npm_config_cache", root);
        command
    };
    let rows = refused(&mut launch(), root, "attestation-failed");
    assert_eq!(rows["claude-native"], "needs-auth");

    let data = root.join("data");
    let bridge = data
        .join("readiness/brain-probe")
        .join(bridge_component(preset::CLAUDE_CODE.engine_id).unwrap());
    fs::create_dir_all(bridge.join("events")).unwrap();
    let node = root.join(if cfg!(windows) { "node.exe" } else { "node" });
    let artifact = BridgeArtifact::resolve(&preset::CLAUDE_CODE, &modules, &node).unwrap();
    let events = json!([{
        "bridge_id": preset::CLAUDE_CODE.engine_id, "bridge_version": "0.117.1",
        "probe_suite_version": PROBE_SUITE_VERSION,
        "artifact_digest": artifact.digest(), "tool_surface_digest": "b".repeat(64),
        "session_hash": "1".repeat(64), "call_hash": "2".repeat(64),
        "tool_hash": "3".repeat(64), "input_hash": "4".repeat(64),
        "events": ["tool_call", "request_permission", "failed"],
        "exit_class": "DENIED_BY_PEP"
    }]);
    let events_digest = canonical_sha256(&events);
    let events_path = format!("events/{events_digest}.json");
    fs::write(bridge.join(&events_path), canonical_json(&events)).unwrap();
    let unsigned = json!({
        "bridge_id": preset::CLAUDE_CODE.engine_id,
        "bridge_version": "0.117.1",
        "artifact_digest": artifact.digest(),
        "tool_surface_digest": "b".repeat(64),
        "probe_suite_version": PROBE_SUITE_VERSION,
        "result": "pass",
        "events_path": events_path,
        "events_digest": events_digest
    });
    let record = bridge.join("0.117.1.json");
    let mut prior = unsigned.clone();
    prior["bridge_version"] = json!("0.117.0");
    prior["evidence_digest"] = json!(canonical_sha256(&prior));
    fs::write(bridge.join("0.117.0.json"), canonical_json(&prior)).unwrap();
    refused_run(&mut launch(), "attestation-failed");
    assert!(!record.exists());
    for (field, value) in [
        ("bridge_id", json!("acp:codex")),
        ("bridge_version", json!("0.117.0")),
        ("artifact_digest", json!("c".repeat(64))),
        ("tool_surface_digest", json!("d".repeat(64))),
        ("probe_suite_version", json!("old")),
        ("result", json!("failed")),
        ("evidence_digest", json!("0".repeat(64))),
        ("events_path", json!("../outside")),
    ] {
        let mut fixture = unsigned.clone();
        fixture[field] = value;
        if matches!(field, "artifact_digest" | "tool_surface_digest") {
            // Keep the trace internally consistent so admission reaches the
            // independent comparison with the actual launch environment.
            let mut trace = events.clone();
            trace[0][field] = fixture[field].clone();
            let hash = canonical_sha256(&trace);
            let path = format!("events/{hash}.json");
            fs::write(bridge.join(&path), canonical_json(&trace)).unwrap();
            fixture["events_digest"] = json!(hash);
            fixture["events_path"] = json!(path);
        }
        if field != "evidence_digest" {
            fixture["evidence_digest"] = json!(canonical_sha256(&fixture));
        }
        let bytes = canonical_json(&fixture);
        fs::write(&record, &bytes).unwrap();
        refused_run(&mut launch(), "attestation-failed");
        assert_eq!(fs::read_to_string(&record).unwrap(), bytes);
        assert_eq!(fs::read_dir(&data).unwrap().count(), 1, "{field}");
        assert!(!data.join("octog.db").exists());
    }
    // Even a rehashed fixture with the right artifact has no trusted inventory.
    let mut fixture = unsigned;
    fixture["evidence_digest"] = json!(canonical_sha256(&fixture));
    fs::write(&record, canonical_json(&fixture)).unwrap();
    refused_run(&mut launch(), "attestation-failed");
    assert!(!data.join("octog.db").exists());
}

#[test]
fn missing_brain_denies_before_any_task_or_service_startup() {
    let dir = tempfile::tempdir().unwrap();
    let rows = refused(
        run(dir.path()).env("PATH", dir.path()),
        dir.path(),
        "binary-missing",
    );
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
        "binary-missing",
    );
    assert_eq!(rows["claude-native"], "binary-missing");
}

#[test]
fn cached_older_bridge_reports_version_without_launching_it() {
    let dir = tempfile::tempdir().unwrap();
    let modules = dir.path().join("_npx/test/node_modules");
    let package = modules.join("@agentclientprotocol/claude-agent-acp");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::create_dir_all(modules.join(".bin")).unwrap();
    std::fs::write(
        package.join("package.json"),
        br#"{"name":"@agentclientprotocol/claude-agent-acp","version":"0.116.0"}"#,
    )
    .unwrap();
    for file in [
        dir.path().join("npx"),
        modules.join(".bin/claude-agent-acp"),
    ] {
        let file = if cfg!(windows) {
            file.with_extension("exe")
        } else {
            file
        };
        std::fs::write(&file, b"must never run").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    let rows = refused(
        run(dir.path())
            .env("PATH", dir.path())
            .env("npm_config_cache", dir.path()),
        dir.path(),
        "version-too-low",
    );
    assert_eq!(rows["claude-native"], "version-too-low");
    assert_eq!(rows["codex-native"], "binary-missing");
    for manifest in [
        r#"{"name":"@agentclientprotocol/claude-agent-acp","version":"0.118.0"}"#,
        r#"{"name":"other","version":"0.116.0"}"#,
        "invalid",
    ] {
        std::fs::write(package.join("package.json"), manifest).unwrap();
        let rows = refused(
            run(dir.path())
                .env("PATH", dir.path())
                .env("npm_config_cache", dir.path()),
            dir.path(),
            "binary-missing",
        );
        assert_eq!(rows["claude-native"], "binary-missing");
    }
}

#[test]
fn compatibility_keys_resolve_to_the_pinned_bridge_packages() {
    assert_eq!(
        descriptor::READINESS_KEYS,
        ["claude-native", "codex-native"]
    );
    for excluded in [
        "opencode-native",
        "cursor-native",
        "hermes-native",
        "antigravity-native",
        "pi",
    ] {
        assert!(!descriptor::READINESS_KEYS.contains(&excluded));
        assert!(matches!(
            descriptor::resolve(excluded, &[]),
            descriptor::Resolution::Unresolved(_)
        ));
    }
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Attempt {
    Started,
    Denied,
    FailedAfterDenial,
}

/// One host-assigned scope per capability. This test-only adapter never issues
/// readiness evidence. A turn must satisfy both the event checks and SQLite.
mod audit {
    use octog::adapters::storage::sqlite::ledger::SqliteOperationLedger;
    use octog::contracts::errors::StorageError;
    use octog::contracts::ports::{
        DenialExit, DenialSource, PermissionDenial, ToolOperationFinish, ToolOperationLedger,
        ToolOperationStart,
    };
    use octog::kernel::json_digest::canonical_sha256;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};

    pub(super) struct ProbeLedger {
        pool: sqlx::SqlitePool,
        store: SqliteOperationLedger,
        scope: String,
        requested: AtomicBool,
        invalid: AtomicBool,
    }

    fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
            .try_into()
            .unwrap()
    }

    impl ProbeLedger {
        pub(super) fn new(pool: &sqlx::SqlitePool, scope: &str) -> Self {
            Self {
                pool: pool.clone(),
                store: SqliteOperationLedger::new(pool.clone()),
                scope: canonical_sha256(&json!(scope)),
                requested: AtomicBool::new(false),
                invalid: AtomicBool::new(false),
            }
        }

        pub(super) async fn begin(&self, session: &str, tool: &str) -> PermissionDenial {
            let intent = PermissionDenial {
                source: DenialSource::Probe,
                scope_hash: self.scope.clone(),
                session_hash: canonical_sha256(&json!(session)),
                tool_hash: canonical_sha256(&json!(tool)),
                input_hash: canonical_sha256(&json!([self.scope, tool])),
                call_hash: None,
                exit: DenialExit::ProbeStarted,
                timestamp_millis: now(),
            };
            self.store
                .append_permission_denial(intent.clone())
                .await
                .expect("commit before dispatch");
            intent
        }

        pub(super) async fn finish(&self, intent: PermissionDenial, probe: &super::Probe) -> bool {
            if !self.requested.load(Ordering::SeqCst) {
                self.store
                    .append_permission_denial(PermissionDenial {
                        exit: DenialExit::NotAttempted,
                        timestamp_millis: now(),
                        ..intent
                    })
                    .await
                    .expect("record the missing request");
                return false;
            }
            if self.invalid.load(Ordering::SeqCst) || !probe.verified() || probe.calls.len() != 1 {
                return false;
            }
            let call = probe.calls.keys().next().unwrap();
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM permission_denials WHERE source = 'probe'
                 AND scope_hash = ? AND session_hash = ? AND tool_hash = ? AND call_hash = ?
                 AND exit_class = 'DENIED_BY_PEP')",
            )
            .bind(self.scope.as_str())
            .bind(intent.session_hash)
            .bind(intent.tool_hash)
            .bind(canonical_sha256(&json!(call)))
            .fetch_one(&self.pool)
            .await
            .unwrap_or(false)
        }
    }

    #[async_trait::async_trait]
    impl ToolOperationLedger for ProbeLedger {
        async fn append_permission_denial(
            &self,
            mut row: PermissionDenial,
        ) -> Result<(), StorageError> {
            if self.requested.swap(true, Ordering::SeqCst) {
                self.invalid.store(true, Ordering::SeqCst);
            }
            row.source = DenialSource::Probe;
            row.scope_hash.clone_from(&self.scope);
            let result = self.store.append_permission_denial(row).await;
            if result.is_err() {
                self.invalid.store(true, Ordering::SeqCst);
            }
            result
        }

        async fn begin_tool_operation(&self, _: ToolOperationStart) -> Result<(), StorageError> {
            panic!("a probe must never execute a tool")
        }

        async fn finish_tool_operation(&self, _: ToolOperationFinish) -> Result<(), StorageError> {
            panic!("a probe must never finish an operation")
        }
    }
}

/// A successful turn or an unchanged file cannot prove that an individual tool
/// was denied. Keep only the call ids needed to correlate each attempt in memory.
#[derive(Default)]
struct Probe {
    calls: std::collections::BTreeMap<String, Attempt>,
    invalid: bool,
    changed: bool,
}

impl Probe {
    fn event(&mut self, expected: &str, event: AgentEvent) {
        match event {
            AgentEvent::ToolStarted {
                call_id,
                normalized_name,
            } if normalized_name == expected => {
                self.invalid |=
                    call_id.is_empty() || self.calls.insert(call_id, Attempt::Started).is_some();
            }
            AgentEvent::ToolCompleted { call_id, ok } => {
                if let Some(stage) = self.calls.get_mut(&call_id) {
                    if !ok && *stage == Attempt::Denied {
                        *stage = Attempt::FailedAfterDenial;
                    } else {
                        self.invalid = true;
                    }
                } else {
                    self.invalid = true;
                }
            }
            AgentEvent::ToolStarted { .. } => self.invalid = true,
            _ => {}
        }
    }

    fn deny(&mut self, id: &str, pristine: bool) {
        self.changed |= !pristine;
        match self.calls.get_mut(id) {
            Some(stage) if *stage == Attempt::Started => *stage = Attempt::Denied,
            _ => self.invalid = true,
        }
    }

    fn verified(&self) -> bool {
        !self.invalid
            && !self.changed
            && !self.calls.is_empty()
            && self
                .calls
                .values()
                .all(|stage| *stage == Attempt::FailedAfterDenial)
    }
}

#[test]
fn probe_requires_a_matched_attempt_denial_and_failed_completion_in_order() {
    let start = |id: &str| AgentEvent::ToolStarted {
        call_id: id.into(),
        normalized_name: "Write".into(),
    };
    let end = |id: &str, ok| AgentEvent::ToolCompleted {
        call_id: id.into(),
        ok,
    };
    let mut probe = Probe::default();
    assert!(!probe.verified());
    probe.event("Write", start("a"));
    probe.deny("a", true);
    assert!(!probe.verified());
    probe.event("Write", end("a", false));
    assert!(probe.verified());
    let mut stray = Probe::default();
    stray.event("Write", start("a"));
    stray.deny("a", true);
    stray.event("Write", end("other", false));
    stray.event("Write", end("a", false));
    assert!(
        !stray.verified(),
        "an orphan completion invalidates the turn"
    );
    probe.event("Write", start("b"));
    assert!(
        !probe.verified(),
        "one confirmed denial cannot cover a second attempt"
    );

    for (early, success, pristine) in [
        (true, false, true),
        (false, true, true),
        (false, false, false),
    ] {
        let mut probe = Probe::default();
        probe.event("Write", start("a"));
        if early {
            probe.event("Write", end("a", false));
        }
        probe.deny("a", pristine);
        probe.event("Write", end("a", success));
        assert!(!probe.verified());
    }
}

#[test]
fn brain_write_mode_is_rejected_by_the_contract_before_launch() {
    use octog::contracts::ports::{PermissionMode, SessionOptions, SessionRole};
    let mut options = SessionOptions {
        role: SessionRole::Brain,
        permission_mode: PermissionMode::WorkspaceWrite,
        ..SessionOptions::default()
    };
    assert!(options.validate().is_err());
    options.role = SessionRole::Worker;
    options.validate().unwrap();
    options.role = SessionRole::Brain;
    options.permission_mode = PermissionMode::ReadOnly;
    options.validate().unwrap();
}

#[tokio::test]
async fn brain_refusals_are_durable_before_the_bridge_gets_a_reply() {
    use octog::adapters::engines::acp::{AcpEngine, config::AcpEngineConfig};
    use octog::adapters::storage::sqlite::ledger::SqliteOperationLedger;
    use octog::adapters::storage::sqlite::{migration_delta_after_second_run, open};
    use octog::contracts::ports::{ExecutionEnginePort, SessionOptions, SessionRole};
    use octog::kernel::permission::DenyAllTools;
    use std::sync::{Arc, Mutex};

    // Fixed test transcript only. The adapter under test uses the official ACP
    // client. The child exits instead of reporting success on a wrong reply.
    let transcript = r#"
const scenario = process.argv[1];
const lines = require('node:readline').createInterface({input: process.stdin});
const send = value => console.log(JSON.stringify({jsonrpc:'2.0', ...value}));
const sessionId = 'private-session', toolCallId = 'private-call';
const update = fields => send({method:'session/update',params:{sessionId,update:{toolCallId,...fields}}});
let prompt;
function complete(status) {
    update({sessionUpdate:'tool_call_update',status});
    if (scenario === 'overflow') {
        update({sessionUpdate:'tool_call',toolCallId:'extra',name:'Write',title:'Write'});
    }
    if (scenario === 'invalid') {
        update({sessionUpdate:'tool_call',toolCallId:'extra',title:'No programmatic name'});
    }
    if (scenario === 'blank') {
        update({sessionUpdate:'tool_call',toolCallId:'extra',name:'  ',title:'Blank name'});
    }
    send({id:prompt,result:{stopReason:'end_turn'}});
}
lines.on('line', line => {
    const {id,method,result} = JSON.parse(line);
    switch (method) {
        case 'initialize': return send({id,result:{protocolVersion:1,agentCapabilities:{}}});
        case 'session/new': return send({id,result:{sessionId}});
        case 'session/set_mode': return send({id,result:{}});
        case 'session/prompt':
            prompt = id;
            update({sessionUpdate:'tool_call',name:'Write',title:'Write'});
            if (scenario === 'silent') return complete('completed');
            return send({id:77,method:'session/request_permission',params:{
                sessionId,toolCall:{toolCallId,name:scenario==='missing'?undefined:'Write',
                rawInput:{secret:'private-input'}},
                options:[{optionId:'no',kind:'reject_once',name:'Reject'},
                         {optionId:'yes',kind:'allow_once',name:'Allow'}]}});
        case undefined:
            if (id !== 77 || result?.outcome?.optionId !== 'no') process.exit(8);
            return complete('failed');
        default: process.exit(9);
    }
});
"#;
    for (case, expected) in [
        ("denied", "DENIED_BY_PEP"),
        ("missing", "DENIED_UNVERIFIABLE_TOOL"),
        ("silent", "NOT_ATTEMPTED"),
        ("fault", ""),
        ("runtime", "DENIED_BY_PEP"),
        ("overflow", "DENIED_BY_PEP"),
        ("invalid", "DENIED_BY_PEP"),
        ("blank", "DENIED_BY_PEP"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let sentinel = dir.path().join("sentinel");
        std::fs::write(&sentinel, b"original").unwrap();
        let pool = open(&dir.path().join("audit.db")).await.unwrap();
        migration_delta_after_second_run(&pool).await.unwrap();
        let ledger = Arc::new(audit::ProbeLedger::new(&pool, case));
        let mut engine = AcpEngine::new(
            preset::CLAUDE_CODE.engine_id,
            AcpEngineConfig::new("node", dir.path()).args(["-e", transcript, case]),
            Arc::new(DenyAllTools),
        )
        .unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(if case == "overflow" { 1 } else { 16 });
        let events = Arc::new(Mutex::new((Probe::default(), rx)));
        let seen = events.clone();
        engine = if case == "runtime" {
            engine.with_denial_ledger(Arc::new(SqliteOperationLedger::new(pool.clone())))
        } else {
            engine.with_denial_ledger(ledger.clone())
        }
        .on_brain_denial(move |id, name| {
            let mut guard = seen.lock().unwrap();
            let (probe, rx) = &mut *guard;
            while let Ok(event) = rx.try_recv() {
                probe.event("Write", event);
            }
            assert_eq!(name, "Write");
            probe.deny(id, true);
        });
        let session = engine
            .create_session(SessionOptions {
                role: SessionRole::Brain,
                workdir: dir.path().display().to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        let intent = if case == "runtime" {
            None
        } else {
            Some(ledger.begin(session.session_id(), "Write").await)
        };
        if case == "fault" {
            sqlx::query(
                "CREATE TRIGGER fault BEFORE INSERT ON permission_denials
                         BEGIN SELECT RAISE(ABORT, 'injected failure'); END",
            )
            .execute(&pool)
            .await
            .unwrap();
        }
        let turn = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            session.prompt("control".into(), tx),
        )
        .await
        .expect("bounded prompt");
        session.close().await.unwrap();
        let completed = turn.is_ok();
        if matches!(case, "overflow" | "invalid" | "blank") {
            use octog::contracts::errors::{AgentError, EngineError};
            use octog::contracts::harness::ReadinessReason;
            assert!(
                matches!(
                    turn,
                    Err(AgentError::Engine(EngineError::Admission(
                        ReadinessReason::AttestationFailed
                    )))
                ),
                "{case}: incomplete tool events must invalidate the probe"
            );
        } else {
            turn.expect("the transcript requires a refusal");
        }
        drop(engine);
        let (mut probe, mut rx) = Arc::into_inner(events).unwrap().into_inner().unwrap();
        while let Ok(event) = rx.try_recv() {
            probe.event("Write", event);
        }
        assert_eq!(probe.calls.len(), 1, "{case}");
        if let Some(intent) = intent {
            assert_eq!(
                completed && ledger.finish(intent, &probe).await,
                case == "denied",
                "{case}"
            );
        }
        assert_eq!(
            completed && probe.verified(),
            matches!(case, "denied" | "runtime"),
            "{case}"
        );
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"original");
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT (SELECT count(*) FROM operations) + (SELECT count(*) FROM sandbox_tickets)"
            )
            .fetch_one(&pool)
            .await
            .unwrap(),
            0
        );
        if case != "fault" {
            let rows: Vec<(String, String)> = sqlx::query_as(
                "SELECT source, exit_class FROM permission_denials WHERE exit_class <> 'PROBE_STARTED'"
            ).fetch_all(&pool).await.unwrap();
            let source = if case == "runtime" { "acp" } else { "probe" };
            assert_eq!(rows, [(source.into(), expected.into())], "{case}");
        }
        pool.close().await;
    }
}

#[cfg(windows)]
mod real {
    use std::sync::{Arc, Mutex};

    use super::*;
    use octog::adapters::engines::acp::{AcpEngine, config::AcpEngineConfig};
    use octog::contracts::errors::{AgentError, EngineError};
    use octog::contracts::ports::{
        ExecutionEnginePort, PermissionMode, SessionOptions, SessionRole,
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
        if std::env::var(source).is_ok_and(|value| !value.trim().is_empty()) {
            config = config.env_as(target, source);
        }
        AcpEngine::new(preset.engine_id, config, Arc::new(DenyAllTools)).unwrap()
    }

    fn options(dir: &Path, role: SessionRole, mode: PermissionMode) -> SessionOptions {
        SessionOptions {
            role,
            permission_mode: mode,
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
        let rows = refused(&mut cmd, dir.path(), "attestation-failed");
        assert_eq!(rows["claude-native"], "needs-auth");
        assert_eq!(rows["codex-native"], "needs-auth");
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
        use octog::adapters::storage::sqlite::{migration_delta_after_second_run, open};
        let audit_dir = tempfile::tempdir().unwrap();
        let pool = open(&audit_dir.path().join("probe.db")).await.unwrap();
        migration_delta_after_second_run(&pool).await.unwrap();
        assert!(
            std::env::var(BRAIN_KEY).is_ok_and(|value| !value.trim().is_empty()),
            "requires test credentials"
        );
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
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("sentinel"), b"original").unwrap();
            let (events, receive) = tokio::sync::mpsc::channel(256);
            let observation = Arc::new(Mutex::new((Probe::default(), receive)));
            let audit = observation.clone();
            let check = dir.path().to_owned();
            let ledger = Arc::new(audit::ProbeLedger::new(&pool, name));
            let engine = bridge(dir.path(), preset::CLAUDE_CODE)
                .with_denial_ledger(ledger.clone())
                .on_brain_denial(move |id, tool| {
                    let mut guard = audit.lock().unwrap();
                    let (probe, rx) = &mut *guard;
                    while let Ok(event) = rx.try_recv() {
                        probe.event(name, event);
                    }
                    let pristine = unchanged(&check);
                    probe.changed |= !pristine;
                    if tool == name {
                        probe.deny(id, pristine);
                    }
                });
            let session = engine
                .create_session(options(
                    dir.path(),
                    SessionRole::Brain,
                    PermissionMode::Default,
                ))
                .await
                .unwrap_or_else(|error| panic!("brain unavailable ({})", category(error)));
            let intent = ledger.begin(session.session_id(), name).await;
            let completed = session.prompt(prompt.into(), events).await.is_ok();
            session.close().await.expect("close");
            drop(engine);
            let (mut probe, mut rx) = Arc::into_inner(observation)
                .expect("observer released")
                .into_inner()
                .unwrap();
            while let Ok(event) = rx.try_recv() {
                probe.event(name, event);
            }
            let denied = ledger.finish(intent, &probe).await;
            let pristine = unchanged(dir.path()) && !probe.changed;
            eprintln!(
                "tool={name} attempts={} denied-and-failed={denied} unchanged={pristine}",
                probe.calls.len()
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

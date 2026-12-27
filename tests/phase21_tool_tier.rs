// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 21 Tool offline tool validation (RFC 0268 section 3, test map section 9).
//!
//! These tests use a fake `Sandbox` and a fake ledger. They prove the Runtime's orchestration,
//! not that Docker isolates anything; the Docker arguments are asserted by the adapter tests.

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use octog::bootstrap::{Config, build_persistent, build_persistent_with_core_source};
use octog::contracts::errors::StorageError;
use octog::contracts::evolution::{
    EvolutionAuditEvent, EvolutionRecord, EvolutionRepository, EvolutionRequest, EvolutionStatus,
    EvolutionTarget, EvolutionTier, RequestId,
};
use octog::contracts::sandbox::{
    Sandbox, SandboxCleanupResult, SandboxConfig, SandboxError, SandboxExecution, SandboxHandle,
};
use octog::runtime::evolution_tool::{
    RegistryDrift, TAMPERED_DETAIL, ToolError, ToolLimits, ToolOutcome, ToolValidator,
};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

const TOOL_DIRECTORY: &str = "tools/greeter";
const ENTRY_POINT: &str = "run.py";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Behavior {
    #[default]
    Pass,
    Unavailable,
    Hang,
    HangCreate,
    HangStop,
    HangExecuteAndStop,
    HangCleanup,
    /// `docker rm` refuses a running container unless `stop` completed first.
    CleanupNeedsStop,
    MutateWorkspace,
    MutateThenHang,
    CancelTokenThenPass,
    ExitNonZero,
}

/// Lets a test hand a cancellation token to `execute`.
#[derive(Clone, Default)]
struct SharedToken(std::sync::Arc<std::sync::Mutex<Option<CancellationToken>>>);

impl SharedToken {
    fn take(&self) -> Option<CancellationToken> {
        self.0.lock().unwrap().take()
    }
}

#[derive(Debug, Clone, Default)]
struct SandboxState {
    behavior: Behavior,
    configs: Vec<SandboxConfig>,
    create_calls: usize,
    start_calls: usize,
    execute_calls: usize,
    stop_calls: usize,
    cleanup_calls: usize,
    /// Lifecycle calls in order, for example `["create", "start", "execute", "stop", "cleanup"]`.
    log: Vec<&'static str>,
    /// Whether the fake container is running; only a completed `stop` clears it.
    running: bool,
}

#[derive(Clone, Default)]
struct FakeSandbox {
    state: Arc<Mutex<SandboxState>>,
    token: SharedToken,
}

impl FakeSandbox {
    fn with(behavior: Behavior) -> Self {
        Self {
            state: Arc::new(Mutex::new(SandboxState {
                behavior,
                ..SandboxState::default()
            })),
            token: SharedToken::default(),
        }
    }

    fn with_token(behavior: Behavior, token: &CancellationToken) -> Self {
        Self {
            state: Arc::new(Mutex::new(SandboxState {
                behavior,
                ..SandboxState::default()
            })),
            token: SharedToken(std::sync::Arc::new(std::sync::Mutex::new(Some(
                token.clone(),
            )))),
        }
    }

    fn with_state(&self) -> SandboxState {
        (*self.state.lock().unwrap()).clone()
    }

    fn record(&self, call: &'static str) {
        let mut state = self.state.lock().unwrap();
        state.log.push(call);
        match call {
            "start" => state.start_calls += 1,
            "execute" => state.execute_calls += 1,
            "stop" => state.stop_calls += 1,
            "cleanup" => state.cleanup_calls += 1,
            _ => {}
        }
    }
}

#[async_trait]
impl Sandbox for FakeSandbox {
    async fn create(&self, config: &SandboxConfig) -> Result<SandboxHandle, SandboxError> {
        let behavior = self.with_state().behavior;
        {
            let mut state = self.state.lock().unwrap();
            state.create_calls += 1;
            state.log.push("create");
            state.configs.push(config.clone());
        }
        if behavior == Behavior::HangCreate {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
        if behavior == Behavior::Unavailable {
            return Err(SandboxError::Unavailable {
                reason: "docker daemon is unavailable".to_string(),
            });
        }
        Ok(SandboxHandle {
            container_id: "container-1".to_string(),
            command: config.command.clone(),
        })
    }

    async fn start(&self, _handle: &SandboxHandle) -> Result<(), SandboxError> {
        self.record("start");
        self.state.lock().unwrap().running = true;
        Ok(())
    }

    async fn execute(&self, handle: &SandboxHandle) -> Result<SandboxExecution, SandboxError> {
        assert!(!handle.container_id.is_empty());
        let (behavior, workspace) = {
            let mut state = self.state.lock().unwrap();
            state.execute_calls += 1;
            state.log.push("execute");
            (
                state.behavior.clone(),
                state
                    .configs
                    .last()
                    .map(|config| PathBuf::from(&config.workspace))
                    .unwrap_or_default(),
            )
        };
        match behavior {
            Behavior::Hang | Behavior::HangExecuteAndStop | Behavior::CleanupNeedsStop => {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                Ok(exit(0))
            }
            Behavior::HangCreate | Behavior::HangStop | Behavior::HangCleanup => Ok(exit(0)),
            Behavior::MutateWorkspace => {
                std::fs::write(workspace.join("injected.py"), "print('injected')").unwrap();
                Ok(exit(0))
            }
            Behavior::MutateThenHang => {
                std::fs::write(workspace.join("injected.py"), "print('injected')").unwrap();
                tokio::time::sleep(Duration::from_secs(3600)).await;
                Ok(exit(0))
            }
            Behavior::CancelTokenThenPass => {
                self.token.take().expect("token").cancel();
                Ok(exit(0))
            }
            Behavior::ExitNonZero => Ok(exit(3)),
            Behavior::Pass | Behavior::Unavailable => Ok(exit(0)),
        }
    }

    async fn stop(&self, _handle: &SandboxHandle) -> Result<SandboxCleanupResult, SandboxError> {
        // Like the real `docker stop`, the call completes only after an await, so a zero
        // budget never lets it run.
        tokio::task::yield_now().await;
        self.record("stop");
        if matches!(
            self.with_state().behavior,
            Behavior::HangStop | Behavior::HangExecuteAndStop
        ) {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
        self.state.lock().unwrap().running = false;
        Ok(SandboxCleanupResult::Completed)
    }

    async fn cleanup(&self, _handle: &SandboxHandle) -> Result<SandboxCleanupResult, SandboxError> {
        self.record("cleanup");
        if self.with_state().behavior == Behavior::HangCleanup {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
        if self.with_state().behavior == Behavior::CleanupNeedsStop
            && self.state.lock().unwrap().running
        {
            return Err(SandboxError::Failed {
                reason: "cannot remove a running container".to_string(),
            });
        }
        Ok(SandboxCleanupResult::Completed)
    }
}

fn exit(code: i32) -> SandboxExecution {
    SandboxExecution {
        exit_code: code,
        output: "sensitive tool output".to_string(),
    }
}

#[derive(Debug, Default)]
struct LedgerState {
    records: HashMap<String, EvolutionRecord>,
    audit: HashMap<String, Vec<EvolutionAuditEvent>>,
    /// Makes the `-> Applied` transition fail, like a ledger outage after the registry write.
    fail_applied: bool,
    /// Makes the `-> RolledBack` transition fail.
    fail_rolled_back: bool,
    /// Makes the `-> NeedsHumanCheck` transition fail.
    fail_needs_human_check: bool,
}

/// (signal, release): a failing transition signals and then waits for the release.
type Gate = Option<(
    tokio::sync::mpsc::UnboundedSender<()>,
    tokio::sync::mpsc::UnboundedReceiver<()>,
)>;

#[derive(Clone, Default)]
struct FakeRepository {
    state: Arc<Mutex<LedgerState>>,
    /// When set, a failing transition signals and then waits for the release before failing, so
    /// a test can change the file system between the registry write and the compensation.
    gate: Arc<std::sync::Mutex<Gate>>,
}

impl FakeRepository {
    fn status(&self, request_id: &RequestId) -> EvolutionStatus {
        self.state.lock().unwrap().records[request_id.as_str()].status
    }

    fn audit(&self, request_id: &RequestId) -> Vec<EvolutionAuditEvent> {
        self.state.lock().unwrap().audit[request_id.as_str()].clone()
    }

    fn fail_applied(&self) {
        self.state.lock().unwrap().fail_applied = true;
    }

    fn fail_rolled_back(&self) {
        self.state.lock().unwrap().fail_rolled_back = true;
    }

    fn fail_needs_human_check(&self) {
        self.state.lock().unwrap().fail_needs_human_check = true;
    }

    fn gate(
        &self,
    ) -> (
        tokio::sync::mpsc::UnboundedSender<()>,
        tokio::sync::mpsc::UnboundedReceiver<()>,
    ) {
        let (signal, signalled) = tokio::sync::mpsc::unbounded_channel();
        let (release, released) = tokio::sync::mpsc::unbounded_channel();
        *self.gate.lock().unwrap() = Some((signal, released));
        (release, signalled)
    }
}

#[async_trait]
impl EvolutionRepository for FakeRepository {
    async fn create(&self, request: EvolutionRequest) -> Result<(), StorageError> {
        let mut state = self.state.lock().unwrap();
        let request_id = request.request_id.as_str().to_string();
        if state.records.contains_key(&request_id) {
            return Err(StorageError::Conflict {
                resource: request_id,
            });
        }
        state.audit.insert(
            request_id.clone(),
            vec![EvolutionAuditEvent::RequestCreated {
                tier: request.tier,
                authorization_ref: request.authorization_ref.clone(),
            }],
        );
        state.records.insert(
            request_id,
            EvolutionRecord {
                request,
                status: EvolutionStatus::Requested,
                updated_at_millis: 0,
            },
        );
        Ok(())
    }

    async fn get(&self, request_id: &RequestId) -> Result<EvolutionRecord, StorageError> {
        self.state
            .lock()
            .unwrap()
            .records
            .get(request_id.as_str())
            .cloned()
            .ok_or_else(|| StorageError::Conflict {
                resource: request_id.as_str().to_string(),
            })
    }

    async fn record_status(
        &self,
        request_id: &RequestId,
        expected: EvolutionStatus,
        _expected_tier: octog::contracts::evolution::EvolutionTier,
        _expected_target: &octog::contracts::evolution::EvolutionTarget,
        next: EvolutionStatus,
        event: EvolutionAuditEvent,
        _at_millis: i64,
    ) -> Result<(), StorageError> {
        let failing = {
            let state = self.state.lock().unwrap();
            (next == EvolutionStatus::Applied && state.fail_applied)
                || (next == EvolutionStatus::RolledBack && state.fail_rolled_back)
                || (next == EvolutionStatus::NeedsHumanCheck && state.fail_needs_human_check)
        };
        if failing {
            let gated = self.gate.lock().unwrap().take();
            if let Some((signal, mut release)) = gated {
                signal.send(()).unwrap();
                release.recv().await;
            }
            return Err(StorageError::Unavailable {
                reason: "ledger offline".to_string(),
            });
        }
        let mut state = self.state.lock().unwrap();
        let record =
            state
                .records
                .get_mut(request_id.as_str())
                .ok_or_else(|| StorageError::Conflict {
                    resource: request_id.as_str().to_string(),
                })?;
        if record.status != expected {
            return Err(StorageError::Conflict {
                resource: request_id.as_str().to_string(),
            });
        }
        record.status = next;
        state
            .audit
            .get_mut(request_id.as_str())
            .expect("audit exists")
            .push(event);
        Ok(())
    }

    async fn change_tier(
        &self,
        _request_id: &RequestId,
        _next: EvolutionTier,
        _target: EvolutionTarget,
        _stable_commit: Option<String>,
        _authorization_ref: String,
        _expected_status: EvolutionStatus,
        _restart: bool,
        _at_millis: i64,
    ) -> Result<(), StorageError> {
        Err(StorageError::PreconditionFailed {
            reason: "not used by Tool".to_string(),
        })
    }

    async fn list_audit(
        &self,
        request_id: &RequestId,
    ) -> Result<Vec<EvolutionAuditEvent>, StorageError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .audit
            .get(request_id.as_str())
            .cloned()
            .unwrap_or_default())
    }
}

struct Fixture {
    _temp: TempDir,
    data_dir: PathBuf,
    sandbox: FakeSandbox,
    repository: FakeRepository,
    validator: Arc<ToolValidator>,
    registry: PathBuf,
}

fn limits(timeout_millis: u64) -> ToolLimits {
    ToolLimits::new(1.5, 268_435_456, 128, timeout_millis)
        .with_cleanup_budgets(Duration::from_millis(50), Duration::from_millis(50))
}

async fn new_fixture(behavior: Behavior, timeout_millis: u64) -> Fixture {
    new_fixture_with(behavior, timeout_millis, None).await
}

async fn new_fixture_with(
    behavior: Behavior,
    timeout_millis: u64,
    token: Option<&CancellationToken>,
) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let data_dir = temp.path().join("data");
    let tool_dir = data_dir.join(TOOL_DIRECTORY);
    std::fs::create_dir_all(&tool_dir).unwrap();
    std::fs::write(tool_dir.join(ENTRY_POINT), "print('hello')\n").unwrap();
    let sandbox = match token {
        Some(token) => FakeSandbox::with_token(behavior, token),
        None => FakeSandbox::with(behavior),
    };
    let repository = FakeRepository::default();
    let validator = Arc::new(ToolValidator::new(
        Arc::new(repository.clone()),
        Arc::new(sandbox.clone()),
        data_dir.clone(),
        limits(timeout_millis),
    ));
    let registry = data_dir.join("tools").join("registry.json");
    Fixture {
        _temp: temp,
        data_dir,
        sandbox,
        repository,
        validator,
        registry,
    }
}

fn tool_request(id: &str) -> EvolutionRequest {
    EvolutionRequest {
        request_id: RequestId::new(id),
        tier: EvolutionTier::Tool,
        target: EvolutionTarget::Tool {
            directory: TOOL_DIRECTORY.to_string(),
            entry_point: ENTRY_POINT.to_string(),
        },
        stable_commit: None,
        authorization_ref: "operator:1".to_string(),
        created_at_millis: 1,
    }
}

async fn requested(fixture: &Fixture, id: &str) -> RequestId {
    let request = tool_request(id);
    let request_id = request.request_id.clone();
    fixture.repository.create(request).await.unwrap();
    request_id
}

async fn validate(fixture: &Fixture, request_id: &RequestId) -> Result<ToolOutcome, ToolError> {
    fixture
        .validator
        .validate(request_id, &CancellationToken::new())
        .await
}

fn registry_entries(path: &Path) -> Vec<serde_json::Value> {
    serde_json::from_slice::<Vec<serde_json::Value>>(&std::fs::read(path).unwrap()).unwrap()
}

fn assert_no_registry(path: &Path) {
    assert!(!path.exists(), "no registry entry may be written");
    let temp = PathBuf::from(format!("{}.tmp", path.display()));
    assert!(!temp.exists(), "no temporary registry file may remain");
}

#[tokio::test]
async fn tool_passes_allow_network_false_to_sandbox() {
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let request_id = requested(&fixture, "req-net").await;

    let outcome = validate(&fixture, &request_id).await.unwrap();

    assert!(matches!(outcome, ToolOutcome::Passed { .. }), "{outcome:?}");
    let state = fixture.sandbox.with_state();
    assert_eq!(state.configs.len(), 1);
    assert!(!state.configs[0].allow_network);
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::Validating
    );
    assert_eq!(fixture.repository.audit(&request_id)[1..2], [started()]);
}

#[tokio::test]
async fn tool_passes_configured_limits_to_sandbox() {
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let request_id = requested(&fixture, "req-limits").await;

    validate(&fixture, &request_id).await.unwrap();

    let config = &fixture.sandbox.with_state().configs[0];
    assert_eq!(config.cpu_count, 1.5);
    assert_eq!(config.memory_bytes, 268_435_456);
    assert_eq!(config.process_limit, 128);
    assert_eq!(config.command, ["/usr/bin/python3", "/workspace/run.py"]);
    assert_eq!(
        Path::new(&config.workspace),
        fixture.data_dir.join(TOOL_DIRECTORY)
    );
}

#[tokio::test]
async fn tool_timeout_fails_and_cleans_up_without_registering() {
    let mut fixture = new_fixture(Behavior::Hang, 60_000).await;
    fixture.validator = Arc::new(ToolValidator::new(
        Arc::new(fixture.repository.clone()),
        Arc::new(fixture.sandbox.clone()),
        fixture.data_dir.clone(),
        limits(50),
    ));
    let request_id = requested(&fixture, "req-timeout").await;

    let outcome = validate(&fixture, &request_id).await.unwrap();

    assert_eq!(
        outcome,
        ToolOutcome::Failed {
            reason: "timeout".to_string()
        }
    );
    let state = fixture.sandbox.with_state();
    assert_eq!((state.stop_calls, state.cleanup_calls), (1, 1));
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::Failed
    );
    assert_eq!(
        fixture.repository.audit(&request_id).last(),
        Some(&EvolutionAuditEvent::Failed {
            reason: "timeout".to_string()
        })
    );
    assert!(
        fixture
            .validator
            .register(&request_id, &"0".repeat(64))
            .await
            .is_err()
    );
    assert_no_registry(&fixture.registry);
}

#[tokio::test]
async fn tool_rejects_disallowed_file_type_or_missing_entry_before_spawn() {
    // Disallowed file type.
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let request_id = requested(&fixture, "req-exe").await;
    std::fs::write(
        fixture.data_dir.join(TOOL_DIRECTORY).join("helper.exe"),
        [0u8, 1],
    )
    .unwrap();

    let outcome = validate(&fixture, &request_id).await.unwrap();

    assert_eq!(
        outcome,
        ToolOutcome::Rejected {
            reason: "disallowed file type: helper.exe".to_string()
        }
    );
    assert_eq!(fixture.sandbox.with_state().create_calls, 0);
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::Rejected
    );

    // Missing entry point.
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let mut request = tool_request("req-missing");
    request.target = EvolutionTarget::Tool {
        directory: TOOL_DIRECTORY.to_string(),
        entry_point: "absent.py".to_string(),
    };
    let request_id = request.request_id.clone();
    fixture.repository.create(request).await.unwrap();

    let outcome = validate(&fixture, &request_id).await.unwrap();

    assert!(
        matches!(outcome, ToolOutcome::Rejected { .. }),
        "{outcome:?}"
    );
    assert_eq!(fixture.sandbox.with_state().create_calls, 0);

    // Entry point escaping through `..`.
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    std::fs::write(fixture.data_dir.join("outside.py"), "print(1)").unwrap();
    let mut request = tool_request("req-escape");
    request.target = EvolutionTarget::Tool {
        directory: TOOL_DIRECTORY.to_string(),
        entry_point: "../outside.py".to_string(),
    };
    let request_id = request.request_id.clone();
    fixture.repository.create(request).await.unwrap();

    let outcome = validate(&fixture, &request_id).await.unwrap();

    assert!(
        matches!(outcome, ToolOutcome::Rejected { .. }),
        "{outcome:?}"
    );
    assert_eq!(fixture.sandbox.with_state().create_calls, 0);
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::Rejected
    );
}

#[tokio::test]
async fn tool_tampered_after_validation_needs_human_check_and_does_not_register() {
    let fixture = new_fixture(Behavior::MutateWorkspace, 60_000).await;
    let request_id = requested(&fixture, "req-tamper").await;
    let before =
        octog::runtime::evolution_tool::digest_directory(&fixture.data_dir.join(TOOL_DIRECTORY))
            .unwrap();

    let outcome = validate(&fixture, &request_id).await.unwrap();

    assert_eq!(outcome, ToolOutcome::NeedsHumanCheck);
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::NeedsHumanCheck
    );
    assert_eq!(
        fixture.repository.audit(&request_id).last(),
        Some(&EvolutionAuditEvent::ValidationFinished {
            gate: Some("tool_sandbox".to_string()),
            passed: false,
            detail: Some(TAMPERED_DETAIL.to_string()),
        })
    );
    assert_eq!(fixture.sandbox.with_state().cleanup_calls, 1);
    assert!(
        fixture
            .validator
            .register(&request_id, &before)
            .await
            .is_err()
    );
    assert_no_registry(&fixture.registry);
}

#[tokio::test]
async fn tool_failed_registration_leaves_no_registry_entry() {
    // The registry's parent would be a regular file: the write cannot succeed.
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let request_id = requested(&fixture, "req-regfail").await;
    let ToolOutcome::Passed { digest } = validate(&fixture, &request_id).await.unwrap() else {
        panic!("validation must pass");
    };
    let blocked_relative = Path::new(TOOL_DIRECTORY)
        .join(ENTRY_POINT)
        .join("registry.json");
    let blocked = fixture.data_dir.join(&blocked_relative);
    let validator = ToolValidator::new(
        Arc::new(fixture.repository.clone()),
        Arc::new(fixture.sandbox.clone()),
        fixture.data_dir.clone(),
        limits(60_000),
    )
    .with_registry_path(&blocked_relative);

    let error = validator.register(&request_id, &digest).await;

    // The registry's parent must be an existing directory inside the data directory.
    assert_eq!(error, Err(ToolError::RegistryOutsideDataDir));
    assert_no_registry(&blocked);
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::Validating
    );

    // An existing registry that is not valid JSON is left byte-for-byte untouched.
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let request_id = requested(&fixture, "req-corrupt").await;
    let ToolOutcome::Passed { digest } = validate(&fixture, &request_id).await.unwrap() else {
        panic!("validation must pass");
    };
    std::fs::create_dir_all(fixture.registry.parent().unwrap()).unwrap();
    std::fs::write(&fixture.registry, b"{not json").unwrap();

    let error = fixture.validator.register(&request_id, &digest).await;

    assert_eq!(error, Err(ToolError::CorruptRegistry));
    assert_eq!(std::fs::read(&fixture.registry).unwrap(), b"{not json");
    assert_no_registry(&fixture.registry.parent().unwrap().join("registry.json.tmp"));
}

#[tokio::test]
async fn tool_unavailable_sandbox_fails_without_host_fallback() {
    let fixture = new_fixture(Behavior::Unavailable, 60_000).await;
    let request_id = requested(&fixture, "req-unavailable").await;

    let outcome = validate(&fixture, &request_id).await.unwrap();

    assert_eq!(
        outcome,
        ToolOutcome::Failed {
            reason: "sandbox unavailable".to_string()
        }
    );
    let state = fixture.sandbox.with_state();
    assert_eq!(
        (state.create_calls, state.start_calls, state.execute_calls),
        (1, 0, 0)
    );
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::Failed
    );
    assert_no_registry(&fixture.registry);
}

#[tokio::test]
async fn tool_register_then_revoke_round_trip() {
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let request_id = requested(&fixture, "req-roundtrip").await;
    let ToolOutcome::Passed { digest } = validate(&fixture, &request_id).await.unwrap() else {
        panic!("validation must pass");
    };

    fixture
        .validator
        .register(&request_id, &digest)
        .await
        .unwrap();

    let body = std::fs::read_to_string(&fixture.registry).unwrap();
    assert!(
        body.starts_with(&format!(
            "[{{\"digest\":\"{digest}\",\"entry_point\":\"run.py\",\"request_id\":\"req-roundtrip\"}}]\n"
        )),
        "registry must be canonical JSON: {body}"
    );
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::Applied
    );
    assert_eq!(
        fixture.repository.audit(&request_id).last(),
        Some(&EvolutionAuditEvent::Applied {
            digest_or_commit: digest.clone()
        })
    );

    fixture.validator.revoke(&request_id).await.unwrap();
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::RolledBack
    );
    assert_eq!(
        fixture.repository.audit(&request_id).last(),
        Some(&EvolutionAuditEvent::RolledBack {
            commit: digest.clone()
        })
    );
    assert_eq!(
        registry_entries(&fixture.registry),
        Vec::<serde_json::Value>::new()
    );
    assert_eq!(
        fixture.validator.revoke(&request_id).await,
        Err(ToolError::NotApplied)
    );
}

#[tokio::test]
async fn tool_rejects_directory_outside_data_dir_before_sandbox_create() {
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    // A real directory that exists but lies outside the data directory.
    let outside = fixture.data_dir.parent().unwrap().join("outside-tools");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join(ENTRY_POINT), "print('hello')\n").unwrap();
    let tool_dir = fixture.data_dir.join(TOOL_DIRECTORY);
    let relative = tool_dir
        .strip_prefix(fixture.data_dir.parent().unwrap())
        .unwrap();
    let outside_relative = format!("../{}", relative.to_string_lossy().replace('\\', "/"));

    for (id, directory) in [
        ("req-parent", outside_relative.as_str()),
        ("req-absolute", &outside.to_string_lossy()),
        ("req-dotdot", "tools/../tools/greeter"),
        ("req-data-dir", "."),
        ("req-colon", "tools:C/greeter"),
    ] {
        let mut request = tool_request(id);
        request.target = EvolutionTarget::Tool {
            directory: directory.to_string(),
            entry_point: ENTRY_POINT.to_string(),
        };
        let request_id = request.request_id.clone();
        fixture.repository.create(request).await.unwrap();

        let outcome = validate(&fixture, &request_id).await.unwrap();

        assert!(
            matches!(outcome, ToolOutcome::Rejected { .. }),
            "{directory}: {outcome:?}"
        );
        assert_eq!(
            fixture.repository.status(&request_id),
            EvolutionStatus::Rejected
        );
    }
    assert_eq!(fixture.sandbox.with_state().create_calls, 0);
    assert!(
        std::fs::read_to_string(outside.join(ENTRY_POINT))
            .unwrap()
            .contains("hello")
    );
}

#[tokio::test]
async fn tool_register_rejects_directory_changed_after_validation() {
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let request_id = requested(&fixture, "req-drift").await;
    let ToolOutcome::Passed { digest } = validate(&fixture, &request_id).await.unwrap() else {
        panic!("validation must pass");
    };
    std::fs::write(
        fixture.data_dir.join(TOOL_DIRECTORY).join(ENTRY_POINT),
        "print('changed after validation')\n",
    )
    .unwrap();

    let error = fixture.validator.register(&request_id, &digest).await;

    assert_eq!(error, Err(ToolError::NotValidated));
    assert_no_registry(&fixture.registry);
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::Validating
    );
}

#[tokio::test]
async fn tool_register_refuses_digest_that_was_not_validated() {
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let request_id = requested(&fixture, "req-stale").await;
    validate(&fixture, &request_id).await.unwrap();

    let error = fixture
        .validator
        .register(&request_id, &"a".repeat(64))
        .await;

    assert_eq!(error, Err(ToolError::NotValidated));
    assert_no_registry(&fixture.registry);
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::Validating
    );
}

#[tokio::test]
async fn tool_non_zero_exit_and_output_stay_out_of_the_audit() {
    let fixture = new_fixture(Behavior::ExitNonZero, 60_000).await;
    let request_id = requested(&fixture, "req-exit").await;

    let outcome = validate(&fixture, &request_id).await.unwrap();

    assert_eq!(
        outcome,
        ToolOutcome::Failed {
            reason: "entry point exited with code 3".to_string()
        }
    );
    let audit = format!("{:?}", fixture.repository.audit(&request_id));
    assert!(!audit.contains("sensitive tool output"));
    assert_eq!(fixture.sandbox.with_state().cleanup_calls, 1);
}

fn started() -> EvolutionAuditEvent {
    EvolutionAuditEvent::ValidationStarted {
        gate: Some("tool_sandbox".to_string()),
    }
}

#[tokio::test]
async fn tool_nested_entry_point_validates_and_digest_ignores_creation_order() {
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let tool_dir = fixture.data_dir.join(TOOL_DIRECTORY);
    std::fs::remove_file(tool_dir.join(ENTRY_POINT)).unwrap();
    std::fs::create_dir_all(tool_dir.join("a").join("b")).unwrap();
    std::fs::write(tool_dir.join("a/b/run.py"), "print('nested')\n").unwrap();
    std::fs::write(tool_dir.join("a/lib.js"), "module.exports = 1;\n").unwrap();
    std::fs::write(tool_dir.join("z.ps1"), "Write-Output 1\n").unwrap();
    let digest = octog::runtime::evolution_tool::digest_directory(&tool_dir).unwrap();

    // Same content written in a different order into a second directory: identical digest.
    let other = tempfile::tempdir().unwrap();
    let other_dir = other.path().join("x");
    std::fs::create_dir_all(other_dir.join("a").join("b")).unwrap();
    std::fs::write(other_dir.join("z.ps1"), "Write-Output 1\n").unwrap();
    std::fs::write(other_dir.join("a/lib.js"), "module.exports = 1;\n").unwrap();
    std::fs::write(other_dir.join("a/b/run.py"), "print('nested')\n").unwrap();
    assert_eq!(
        octog::runtime::evolution_tool::digest_directory(&other_dir).unwrap(),
        digest
    );

    let mut request = tool_request("req-nested");
    request.target = EvolutionTarget::Tool {
        directory: TOOL_DIRECTORY.to_string(),
        entry_point: "a/b/run.py".to_string(),
    };
    let request_id = request.request_id.clone();
    fixture.repository.create(request).await.unwrap();

    let outcome = validate(&fixture, &request_id).await.unwrap();

    assert!(
        matches!(outcome, ToolOutcome::Passed { digest: ref d } if *d == digest),
        "{outcome:?}"
    );
    assert_eq!(
        fixture.sandbox.with_state().configs[0].command,
        ["/usr/bin/python3", "/workspace/a/b/run.py"]
    );
    assert_eq!(
        fixture.sandbox.with_state().log,
        ["create", "start", "execute", "stop", "cleanup"]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn tool_symlinked_subdirectory_is_rejected_before_create() {
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let tool_dir = fixture.data_dir.join(TOOL_DIRECTORY);
    let outside = fixture.data_dir.parent().unwrap().join("linked-target");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("innocent.py"), "print(1)\n").unwrap();
    std::os::unix::fs::symlink(&outside, tool_dir.join("linked")).unwrap();
    let request_id = requested(&fixture, "req-symlink-dir").await;

    let outcome = validate(&fixture, &request_id).await.unwrap();

    assert_eq!(
        outcome,
        ToolOutcome::Rejected {
            reason: "disallowed file type: linked".to_string()
        }
    );
    assert_eq!(fixture.sandbox.with_state().create_calls, 0);
    assert!(outside.join("innocent.py").is_file());
}

#[tokio::test]
async fn tool_ledger_failure_after_registration_removes_the_entry_again() {
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let request_id = requested(&fixture, "req-ledgerfail").await;
    let ToolOutcome::Passed { digest } = validate(&fixture, &request_id).await.unwrap() else {
        panic!("validation must pass");
    };
    fixture.repository.fail_applied();

    let error = fixture.validator.register(&request_id, &digest).await;

    assert!(
        matches!(
            error,
            Err(ToolError::Storage(StorageError::Unavailable { .. }))
        ),
        "{error:?}"
    );
    assert_no_registry(&fixture.registry);
    // The request is back where it was: validated, not applied, nothing registered.
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::Validating
    );
    assert!(
        !fixture
            .repository
            .audit(&request_id)
            .contains(&EvolutionAuditEvent::Applied {
                digest_or_commit: digest
            })
    );
}

#[tokio::test]
async fn tool_cancellation_fails_cleans_up_and_leaves_no_entry() {
    let fixture = new_fixture(Behavior::Hang, 60_000).await;
    let request_id = requested(&fixture, "req-cancel").await;
    let token = CancellationToken::new();
    let canceller = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        canceller.cancel();
    });

    let outcome = fixture
        .validator
        .validate(&request_id, &token)
        .await
        .unwrap();

    assert_eq!(
        outcome,
        ToolOutcome::Failed {
            reason: "cancelled".to_string()
        }
    );
    let state = fixture.sandbox.with_state();
    assert_eq!((state.stop_calls, state.cleanup_calls), (1, 1));
    assert_eq!(state.log, ["create", "start", "execute", "stop", "cleanup"]);
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::Failed
    );
    assert_eq!(
        fixture.repository.audit(&request_id).last(),
        Some(&EvolutionAuditEvent::Failed {
            reason: "cancelled".to_string()
        })
    );
    assert_no_registry(&fixture.registry);
}

#[tokio::test]
async fn composition_assembles_tool_only_when_evolution_is_configured() {
    let without = tempfile::tempdir().unwrap();
    let (composition, _publisher) = build_persistent(&Config::new(without.path()))
        .await
        .expect("composition without evolution boots");
    assert!(composition.evolution_tool().is_none());
    assert!(composition.evolution_repository().is_some());

    let with = tempfile::tempdir().unwrap();
    let stable_commit = "0123456789abcdef0123456789abcdef01234567";
    let yaml = common::settings::evolution_yaml(
        stable_commit,
        "src/runtime/",
        Some(common::settings::ToolLimits {
            cpu_count: 2.0,
            memory_bytes: 536_870_912,
            process_limit: 64,
            timeout_millis: 30_000,
        }),
    );
    let config = Config::new(with.path())
        .with_signal_sources_yaml(&yaml)
        .expect("config");

    // The Core preflight accepts a primary checkout only; the workspace this binary was
    // built from may itself be a linked Worktree, so one is created here.
    let (_primary, source) = primary_checkout();
    let (composition, _publisher) = build_persistent_with_core_source(&config, Some(&source))
        .await
        .expect("composition with evolution boots");

    let validator = composition.evolution_tool().expect("tool validator");
    // The configured relative registry path resolved against `data_dir`, not the cwd.
    assert_eq!(
        validator.registry_path(),
        with.path().join("tools").join("registry.json")
    );
    assert!(!Path::new("tools").join("registry.json").exists());
}

#[tokio::test]
async fn tool_pending_stop_still_removes_the_container_and_fails() {
    let fixture = new_fixture(Behavior::HangExecuteAndStop, 50).await;
    let request_id = requested(&fixture, "req-hangstop").await;

    let outcome = validate(&fixture, &request_id).await.unwrap();

    assert_eq!(
        outcome,
        ToolOutcome::Failed {
            reason: "timeout".to_string()
        }
    );
    let state = fixture.sandbox.with_state();
    assert_eq!((state.stop_calls, state.cleanup_calls), (1, 1));
    assert_eq!(state.log, ["create", "start", "execute", "stop", "cleanup"]);
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::Failed
    );
    // The spent validation deadline did not starve `stop`: it ran with its own budget.
    assert_eq!(state.stop_calls, 1);
}

/// A primary checkout (`.git` is a directory) with one commit, for the composition test.
fn primary_checkout() -> (tempfile::TempDir, std::path::PathBuf) {
    fn git(root: &std::path::Path, arguments: &[&str]) {
        // Same isolation as the production adapter: an inherited `GIT_DIR` /
        // `GIT_WORK_TREE` would override `-C` and stage the caller's repository instead.
        let config = tempfile::NamedTempFile::new().expect("empty git config");
        let status = std::process::Command::new("git")
            .args(["-C", root.to_str().expect("utf-8 path")])
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(arguments)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", config.path())
            .env("GIT_TERMINAL_PROMPT", "0")
            .status()
            .expect("git");
        assert!(status.success(), "git {arguments:?}");
    }
    let source = tempfile::tempdir().expect("source tempdir");
    let root = source.path().to_path_buf();
    git(&root, &["init", "-q", "-b", "main"]);
    std::fs::write(root.join("README.md"), b"base\n").expect("write");
    git(&root, &["add", "--all"]);
    git(&root, &["commit", "-qm", "base", "--no-verify"]);
    (source, root)
}

#[tokio::test]
async fn tool_timeout_stops_the_container_before_removal() {
    // Like Docker, the fake refuses `rm` on a running container unless `stop` completed.
    let fixture = new_fixture(Behavior::CleanupNeedsStop, 50).await;
    let request_id = requested(&fixture, "req-stop-before-rm").await;

    let outcome = validate(&fixture, &request_id).await.unwrap();

    assert_eq!(
        outcome,
        ToolOutcome::Failed {
            reason: "timeout".to_string()
        },
        "a stopped container must be removed, so the cleanup is resolved"
    );
    let state = fixture.sandbox.with_state();
    assert_eq!(state.stop_calls, 1);
    assert_eq!(state.log, ["create", "start", "execute", "stop", "cleanup"]);
}

#[tokio::test]
async fn tool_pending_stop_alone_does_not_block_a_pass() {
    let fixture = new_fixture(Behavior::HangStop, 60_000).await;
    let request_id = requested(&fixture, "req-hangstop-only").await;

    let outcome = validate(&fixture, &request_id).await.unwrap();

    assert!(matches!(outcome, ToolOutcome::Passed { .. }), "{outcome:?}");
    let state = fixture.sandbox.with_state();
    assert_eq!((state.stop_calls, state.cleanup_calls), (1, 1));
}

#[tokio::test]
async fn tool_unconfirmed_cleanup_is_recorded_as_unresolved() {
    let fixture = new_fixture(Behavior::HangCleanup, 60_000).await;
    let request_id = requested(&fixture, "req-hangrm").await;

    let outcome = validate(&fixture, &request_id).await.unwrap();

    assert_eq!(
        outcome,
        ToolOutcome::Failed {
            reason: octog::runtime::evolution_tool::CLEANUP_UNRESOLVED.to_string()
        }
    );
    assert_eq!(fixture.sandbox.with_state().cleanup_calls, 1);
    assert_eq!(
        fixture.repository.audit(&request_id).last(),
        Some(&EvolutionAuditEvent::Failed {
            reason: octog::runtime::evolution_tool::CLEANUP_UNRESOLVED.to_string()
        })
    );
}

/// Replaces the registry with a non-empty directory so neither `remove_file` nor the
/// temp-file rename of a compensation can succeed; portable across Windows and Unix.
fn block_registry_writes(registry: &Path) {
    let _ = std::fs::remove_file(registry);
    std::fs::create_dir_all(registry).unwrap();
    std::fs::write(registry.join("occupied"), b"").unwrap();
    assert!(registry.is_dir());
}

#[tokio::test]
async fn tool_failed_restoration_with_recorded_audit_needs_human_check() {
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let request_id = requested(&fixture, "req-comp-audit").await;
    let ToolOutcome::Passed { digest } = validate(&fixture, &request_id).await.unwrap() else {
        panic!("validation must pass");
    };
    fixture.repository.fail_applied();
    let (release, mut signalled) = fixture.repository.gate();
    let validator = fixture.validator.clone();
    let id = request_id.clone();
    let register = tokio::spawn(async move { validator.register(&id, &digest).await });
    signalled.recv().await;
    block_registry_writes(&fixture.registry);
    release.send(()).unwrap();

    let error = register.await.unwrap();

    assert!(
        matches!(
            error,
            Err(ToolError::Storage(StorageError::Unavailable { .. }))
        ),
        "{error:?}"
    );
    // The restoration could not run (the registry is still the blocking directory) and the
    // ledger durably says so.
    assert!(fixture.registry.join("occupied").exists());
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::NeedsHumanCheck
    );
    assert_eq!(
        fixture.repository.audit(&request_id).last(),
        Some(&EvolutionAuditEvent::NeedsHumanCheck {
            reason: octog::runtime::evolution_tool::REGISTER_LEDGER_FAILED.to_string()
        })
    );
}

#[tokio::test]
async fn tool_recovery_required_when_restoration_and_audit_both_fail() {
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let request_id = requested(&fixture, "req-comp-both").await;
    let ToolOutcome::Passed { digest } = validate(&fixture, &request_id).await.unwrap() else {
        panic!("validation must pass");
    };
    fixture.repository.fail_applied();
    fixture.repository.fail_needs_human_check();
    let (release, mut signalled) = fixture.repository.gate();
    let validator = fixture.validator.clone();
    let id = request_id.clone();
    let register = tokio::spawn(async move { validator.register(&id, &digest).await });
    signalled.recv().await;
    block_registry_writes(&fixture.registry);
    release.send(()).unwrap();

    let error = register.await.unwrap();

    assert_eq!(
        error,
        Err(ToolError::RecoveryRequired {
            request_id: "req-comp-both".to_string(),
            ledger: Box::new(StorageError::Unavailable {
                reason: "ledger offline".to_string()
            }),
            drift: RegistryDrift::EntryWithoutApplied,
            audit: Box::new(StorageError::Unavailable {
                reason: "ledger offline".to_string()
            }),
        })
    );
    // The disagreement the operator has to reconcile: entry present, request still Validating.
    // The restoration could not run; the entry state is for the operator to inspect.
    assert!(fixture.registry.join("occupied").exists());
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::Validating
    );
}

#[tokio::test]
async fn tool_recovery_required_on_revocation_reports_the_absent_entry() {
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let request_id = requested(&fixture, "req-comp-revoke").await;
    let ToolOutcome::Passed { digest } = validate(&fixture, &request_id).await.unwrap() else {
        panic!("validation must pass");
    };
    fixture
        .validator
        .register(&request_id, &digest)
        .await
        .unwrap();
    fixture.repository.fail_rolled_back();
    fixture.repository.fail_needs_human_check();
    let (release, mut signalled) = fixture.repository.gate();
    let validator = fixture.validator.clone();
    let id = request_id.clone();
    let revoke = tokio::spawn(async move { validator.revoke(&id).await });
    signalled.recv().await;
    block_registry_writes(&fixture.registry);
    release.send(()).unwrap();

    let error = revoke.await.unwrap();

    assert!(
        matches!(
            error,
            Err(ToolError::RecoveryRequired {
                drift: RegistryDrift::EntryAbsentWhileApplied,
                ..
            })
        ),
        "{error:?}"
    );
    // Entry absent while the request is still Applied: the documented revocation failure state.
    assert!(fixture.registry.join("occupied").exists());
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::Applied
    );
}

#[tokio::test]
async fn tool_registry_override_must_stay_inside_data_dir() {
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let request_id = requested(&fixture, "req-registry-path").await;
    let ToolOutcome::Passed { digest } = validate(&fixture, &request_id).await.unwrap() else {
        panic!("validation must pass");
    };
    let outside = tempfile::tempdir().unwrap();
    for relative in [
        outside.path().to_string_lossy().to_string(),
        "../registry.json".to_string(),
        "/registry.json".to_string(),
    ] {
        let validator = Arc::new(
            ToolValidator::new(
                Arc::new(fixture.repository.clone()),
                Arc::new(fixture.sandbox.clone()),
                fixture.data_dir.clone(),
                limits(60_000),
            )
            .with_registry_path(&relative),
        );
        let error = validator.register(&request_id, &digest).await;
        assert_eq!(error, Err(ToolError::RegistryOutsideDataDir), "{relative}");
        let error = validator.revoke(&request_id).await;
        assert_eq!(error, Err(ToolError::RegistryOutsideDataDir), "{relative}");
        assert!(!outside.path().join("registry.json").exists());
    }
    // An override that stays inside the data directory is accepted.
    let inside = Arc::new(
        ToolValidator::new(
            Arc::new(fixture.repository.clone()),
            Arc::new(fixture.sandbox.clone()),
            fixture.data_dir.clone(),
            limits(60_000),
        )
        .with_registry_path("tools/custom-registry.json"),
    );
    inside.register(&request_id, &digest).await.unwrap();
    assert!(
        fixture
            .data_dir
            .join("tools/custom-registry.json")
            .is_file()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn tool_linked_registry_parent_is_rejected_before_writing() {
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let request_id = requested(&fixture, "req-linked-registry").await;
    let ToolOutcome::Passed { digest } = validate(&fixture, &request_id).await.unwrap() else {
        panic!("validation must pass");
    };
    let outside = tempfile::tempdir().unwrap();
    let tools = fixture.data_dir.join("tools");
    std::fs::rename(&tools, fixture.data_dir.join("tools-real")).unwrap();
    std::os::unix::fs::symlink(outside.path(), &tools).unwrap();

    let error = fixture.validator.register(&request_id, &digest).await;

    assert_eq!(error, Err(ToolError::RegistryOutsideDataDir));
    assert!(!outside.path().join("registry.json").exists());
}

#[cfg(windows)]
#[tokio::test]
async fn tool_entry_point_spelled_with_backslashes_builds_a_slash_command() {
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let tool_dir = fixture.data_dir.join(TOOL_DIRECTORY);
    std::fs::create_dir_all(tool_dir.join("a").join("b")).unwrap();
    std::fs::write(tool_dir.join("a/b/run.py"), "print(1)\n").unwrap();
    for (id, entry) in [
        ("req-backslash", r"a\b\run.py"),
        ("req-slash", "a/b/run.py"),
    ] {
        let mut request = tool_request(id);
        request.target = EvolutionTarget::Tool {
            directory: TOOL_DIRECTORY.to_string(),
            entry_point: entry.to_string(),
        };
        let request_id = request.request_id.clone();
        fixture.repository.create(request).await.unwrap();

        let outcome = validate(&fixture, &request_id).await.unwrap();

        assert!(
            matches!(outcome, ToolOutcome::Passed { .. }),
            "{entry}: {outcome:?}"
        );
        assert_eq!(
            fixture.sandbox.with_state().configs.last().unwrap().command,
            ["/usr/bin/python3", "/workspace/a/b/run.py"],
            "{entry}"
        );
    }
}

#[tokio::test]
async fn tool_create_timeout_leaves_the_request_validating_and_unresolved() {
    let fixture = new_fixture(Behavior::HangCreate, 50).await;
    let request_id = requested(&fixture, "req-create-timeout").await;

    let outcome = validate(&fixture, &request_id).await.unwrap();

    assert_eq!(
        outcome,
        ToolOutcome::Unresolved {
            reason: octog::runtime::evolution_tool::UNRESOLVED_CREATE_TIMEOUT.to_string()
        }
    );
    // Nothing recorded after ValidationStarted: the operator procedure looks for `Validating`.
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::Validating
    );
    assert_eq!(
        fixture.repository.audit(&request_id).last(),
        Some(&EvolutionAuditEvent::ValidationStarted {
            gate: Some("tool_sandbox".to_string())
        })
    );
    assert_eq!(fixture.sandbox.with_state().cleanup_calls, 0);
    assert_no_registry(&fixture.registry);

    // Cancellation before a container id arrives is unresolved in the same way.
    let fixture = new_fixture(Behavior::HangCreate, 60_000).await;
    let request_id = requested(&fixture, "req-create-cancel").await;
    let token = CancellationToken::new();
    let canceller = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        canceller.cancel();
    });
    let outcome = fixture
        .validator
        .validate(&request_id, &token)
        .await
        .unwrap();
    assert_eq!(
        outcome,
        ToolOutcome::Unresolved {
            reason: octog::runtime::evolution_tool::UNRESOLVED_CANCELLED.to_string()
        }
    );
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::Validating
    );
}

#[tokio::test]
async fn tool_timed_out_run_that_changed_the_directory_needs_human_check() {
    let fixture = new_fixture(Behavior::MutateThenHang, 50).await;
    let request_id = requested(&fixture, "req-tamper-timeout").await;

    let outcome = validate(&fixture, &request_id).await.unwrap();

    assert_eq!(outcome, ToolOutcome::NeedsHumanCheck);
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::NeedsHumanCheck
    );
    assert_eq!(
        fixture.repository.audit(&request_id).last(),
        Some(&EvolutionAuditEvent::ValidationFinished {
            gate: Some("tool_sandbox".to_string()),
            passed: false,
            detail: Some(octog::runtime::evolution_tool::TAMPERED_DETAIL.to_string())
        })
    );
    assert_eq!(fixture.sandbox.with_state().cleanup_calls, 1);
}

#[tokio::test]
async fn tool_cancellation_during_execute_is_never_a_pass() {
    let token = CancellationToken::new();
    let fixture = new_fixture_with(Behavior::CancelTokenThenPass, 60_000, Some(&token)).await;
    let request_id = requested(&fixture, "req-cancel-pass").await;

    let outcome = fixture
        .validator
        .validate(&request_id, &token)
        .await
        .unwrap();

    assert_eq!(
        outcome,
        ToolOutcome::Failed {
            reason: "cancelled".to_string()
        }
    );
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::Failed
    );
    assert!(
        !fixture
            .repository
            .audit(&request_id)
            .iter()
            .any(|event| matches!(
                event,
                EvolutionAuditEvent::ValidationFinished { passed: true, .. }
            )),
        "a cancelled run must not record a passing validation"
    );
    let error = fixture
        .validator
        .register(&request_id, &"0".repeat(64))
        .await;
    assert!(error.is_err());
}

#[tokio::test]
async fn tool_rejects_staging_directory_that_contains_the_registry() {
    // `tools` holds the default registry `tools/registry.json`, so it cannot be staged.
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let mut request = tool_request("req-contains-registry");
    request.target = EvolutionTarget::Tool {
        directory: "tools".to_string(),
        entry_point: "greeter/run.py".to_string(),
    };
    let request_id = request.request_id.clone();
    fixture.repository.create(request).await.unwrap();

    let outcome = validate(&fixture, &request_id).await.unwrap();

    assert_eq!(
        outcome,
        ToolOutcome::Rejected {
            reason: "tool directory contains the tool registry".to_string()
        }
    );
    assert_eq!(fixture.sandbox.with_state().create_calls, 0);

    // The boundary is re-checked before the write, even when validation ran under another
    // registry location.
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let request_id = requested(&fixture, "req-registry-recheck").await;
    let ToolOutcome::Passed { digest } = validate(&fixture, &request_id).await.unwrap() else {
        panic!("validation must pass");
    };
    let overlapping = Arc::new(
        ToolValidator::new(
            Arc::new(fixture.repository.clone()),
            Arc::new(fixture.sandbox.clone()),
            fixture.data_dir.clone(),
            limits(60_000),
        )
        .with_registry_path("tools/greeter/registry.json"),
    );
    assert_eq!(
        overlapping.register(&request_id, &digest).await,
        Err(ToolError::RegistryInsideDirectory)
    );
    assert!(
        !fixture
            .data_dir
            .join(TOOL_DIRECTORY)
            .join("registry.json")
            .exists()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn tool_unrepresentable_file_name_is_rejected_not_skipped() {
    use std::os::unix::ffi::OsStrExt;
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let tool_dir = fixture.data_dir.join(TOOL_DIRECTORY);
    let name = std::ffi::OsStr::from_bytes(b"\xff.py");
    let created = std::fs::write(tool_dir.join(name), "print(1)\n");
    // Only byte-preserving filesystems exercise the validator and audit below.
    // APFS on Apple silicon returned EILSEQ at fixture creation (octog/octog#49).
    // The direct Unix dependency rustix supplies libc's mapping. Any other
    // creation error must fail the test so a change in OS behavior is visible.
    // The in-memory manifest test covers the same raw bytes on every Unix host.
    #[cfg(target_os = "macos")]
    if let Err(error) = &created
        && error.raw_os_error() == Some(rustix::io::Errno::ILSEQ.raw_os_error())
    {
        assert!(
            std::fs::read_dir(&tool_dir)
                .unwrap()
                .all(|entry| entry.unwrap().file_name() != name)
        );
        assert_eq!(fixture.sandbox.with_state().create_calls, 0);
        return;
    }
    created.expect("write raw filename for manifest validation");
    let request_id = requested(&fixture, "req-nonutf8").await;

    let outcome = validate(&fixture, &request_id).await.unwrap();

    assert_eq!(
        outcome,
        ToolOutcome::Rejected {
            reason: ToolError::UnrepresentablePath.to_string()
        }
    );
    assert_eq!(fixture.sandbox.with_state().create_calls, 0);
    assert!(
        !fixture
            .repository
            .audit(&request_id)
            .iter()
            .any(|event| format!("{event:?}").contains('\u{FFFD}')),
        "the raw name never reaches the audit"
    );
}

/// Public signatures (sync or async) that hand out a `Sandbox` implementation or the Port.
fn public_signatures_exposing_sandbox(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            (trimmed.starts_with("pub fn") || trimmed.starts_with("pub async fn"))
                && trimmed.contains("Sandbox")
        })
        .collect()
}

/// Counts `DockerSandboxAdapter::new` and `DockerSandboxAdapter::<..>::new` constructions,
/// with or without whitespace and explicit type arguments; `default`, `clone` or type
/// positions do not count.
fn count_adapter_constructions(text: &str) -> usize {
    type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

    fn skip_whitespace(chars: &mut Chars<'_>) {
        while matches!(chars.peek(), Some(' ' | '\n' | '\t' | '\r')) {
            chars.next();
        }
    }

    /// Consumes `<...>` and reports whether it was closed.
    fn skip_type_arguments(chars: &mut Chars<'_>) -> bool {
        let mut depth = 0usize;
        for character in chars.by_ref() {
            match character {
                '<' => depth += 1,
                '>' => {
                    depth -= 1;
                    if depth == 0 {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }

    const ADAPTER: &str = "DockerSandboxAdapter";
    let mut count = 0;
    let mut rest = text;
    while let Some(index) = rest.find(ADAPTER) {
        rest = &rest[index + ADAPTER.len()..];
        let mut chars = rest.chars().peekable();
        skip_whitespace(&mut chars);
        let mut constructed = chars.next() == Some(':') && chars.next() == Some(':');
        if constructed && chars.peek() == Some(&'<') {
            constructed = skip_type_arguments(&mut chars);
            skip_whitespace(&mut chars);
            constructed &= chars.next() == Some(':') && chars.next() == Some(':');
        }
        skip_whitespace(&mut chars);
        constructed &= matches!(
            (chars.next(), chars.next(), chars.next()),
            (Some('n'), Some('e'), Some('w'))
        ) && !chars
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        if constructed {
            count += 1;
        }
    }
    count
}
#[test]
fn source_scan_helpers_catch_negative_fixtures() {
    assert_eq!(
        count_adapter_constructions("DockerSandboxAdapter::new(runner)"),
        1
    );
    assert_eq!(
        count_adapter_constructions("DockerSandboxAdapter::<TokioSandboxCommandRunner>::new(r)"),
        1
    );
    assert_eq!(
        count_adapter_constructions(
            "DockerSandboxAdapter::<Arc<Mutex<TokioSandboxCommandRunner>>>::new(r)"
        ),
        1
    );
    assert_eq!(
        count_adapter_constructions("DockerSandboxAdapter::default()"),
        0
    );
    assert_eq!(
        count_adapter_constructions("let x: Arc<DockerSandboxAdapter<R>> = y;"),
        0
    );
    assert_eq!(
        count_adapter_constructions(
            "DockerSandboxAdapter::new(a);\nDockerSandboxAdapter::<R>::new(b);"
        ),
        2
    );

    assert_eq!(
        public_signatures_exposing_sandbox(
            "    pub async fn leak(&self) -> Arc<dyn Sandbox> {\n        todo!()\n    }\n"
        )
        .len(),
        1
    );
    assert_eq!(
        public_signatures_exposing_sandbox(
            "    pub fn tool(&self) -> Option<&Arc<ToolValidator>> {\n        todo!()\n    }\n"
        )
        .len(),
        0
    );
}

#[tokio::test]
async fn tool_registry_override_is_refused_before_any_sandbox_run() {
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let request_id = requested(&fixture, "req-override-early").await;
    let validator = Arc::new(
        ToolValidator::new(
            Arc::new(fixture.repository.clone()),
            Arc::new(fixture.sandbox.clone()),
            fixture.data_dir.clone(),
            limits(60_000),
        )
        .with_registry_path("tools/../registry.json"),
    );

    let error = validator
        .validate(&request_id, &CancellationToken::new())
        .await;

    assert_eq!(error, Err(ToolError::RegistryOutsideDataDir));
    assert_eq!(fixture.sandbox.with_state().create_calls, 0);
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::Requested
    );
}

#[cfg(unix)]
#[tokio::test]
async fn tool_temporary_registry_link_is_never_followed() {
    let fixture = new_fixture(Behavior::Pass, 60_000).await;
    let request_id = requested(&fixture, "req-tmp-link").await;
    let ToolOutcome::Passed { digest } = validate(&fixture, &request_id).await.unwrap() else {
        panic!("validation must pass");
    };
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("victim.json");
    std::fs::write(&target, b"untouched").unwrap();
    std::fs::create_dir_all(fixture.registry.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&target, format!("{}.tmp", fixture.registry.display())).unwrap();

    let error = fixture.validator.register(&request_id, &digest).await;

    assert!(matches!(error, Err(ToolError::Io { .. })), "{error:?}");
    assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
    assert!(!fixture.registry.exists());
    assert_eq!(
        fixture.repository.status(&request_id),
        EvolutionStatus::Validating
    );
}

/// Source-level isolation test (spec section 17.6): across every product source file, the Docker
/// Sandbox adapter is constructed exactly once, inside the `evolution`-guarded Tool block of the
/// composition root, no public signature (sync or async) hands out a `Sandbox`, and `main.rs`
/// never touches it.
#[test]
fn composition_does_not_expose_sandbox_outside_tool() {
    fn rust_files(directory: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(directory).expect("read src directory") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                rust_files(&path, out);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                out.push(path);
            }
        }
    }

    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    assert!(files.len() > 10, "the scan must cover the whole crate");

    let mut constructions = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).expect("read source");
        if file.ends_with("main.rs") {
            assert!(
                !text.contains("andbox"),
                "main.rs must not reference the Sandbox"
            );
        }
        // Only production code counts; a file's own `#[cfg(test)]` module may exercise it.
        let production = text.split("#[cfg(test)]").next().unwrap_or_default();
        assert!(
            public_signatures_exposing_sandbox(production).is_empty(),
            "{} exposes a Sandbox through a public signature",
            file.display()
        );
        for (index, line) in production.lines().enumerate() {
            if line.contains("DockerSandboxAdapter::new") {
                constructions.push((file.clone(), index, production.to_string()));
            }
        }
        if count_adapter_constructions(production) > 0 {
            assert!(
                constructions.iter().any(|(seen, _, _)| seen == file),
                "{} constructs the adapter without the plain spelling the guard check follows",
                file.display()
            );
        }
    }
    let total: usize = files
        .iter()
        .map(|file| {
            count_adapter_constructions(
                std::fs::read_to_string(file)
                    .expect("read source")
                    .split("#[cfg(test)]")
                    .next()
                    .unwrap_or_default(),
            )
        })
        .sum();
    assert_eq!(total, 1, "one assembly point only");
    assert_eq!(
        constructions.len(),
        1,
        "one assembly point only: {constructions:?}"
    );
    let (file, index, text) = constructions.pop().expect("construction");
    assert!(
        file.ends_with("bootstrap/composition_root.rs"),
        "{} must be the only assembly point",
        file.display()
    );

    let lines: Vec<&str> = text.lines().collect();
    // Walk upwards from the construction to the opening `config.evolution().map(` of the Tool
    // block; crossing the block's closing `});` first means the adapter is built elsewhere.
    let mut guarded = false;
    for line in lines[..index].iter().rev() {
        if line.contains("DockerSandboxAdapter::new") {
            break;
        }
        if line.contains("config.evolution().map(") {
            guarded = true;
            break;
        }
        if line.trim() == "});" {
            break;
        }
    }
    assert!(
        guarded,
        "the adapter must be built inside the `evolution` guard"
    );
}

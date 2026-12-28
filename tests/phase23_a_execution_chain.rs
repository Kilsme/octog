// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 23-A execution-chain acceptance tests (RFC 0006 §2.5, §3.4 P23-A).
//!
//! These tests use a temporary SQLite database and a scripted stdio MCP server; they never touch
//! `~/.octog` or any real harness. The mock server is repository test code.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use common::{FakeProvider, Reply};
use octog::adapters::mcp::{McpServerSpec, McpToolProxy};
use octog::adapters::storage::sqlite::ledger::{
    SqliteOperationLedger, SqliteStartupReconciliation,
};
use octog::adapters::storage::sqlite::{migration_delta_after_second_run, open};
use octog::bootstrap::composition_root::{ToolGovernance, build_persistent_with_governance};
use octog::bootstrap::{Config, LlmSettings, build, build_persistent};
use octog::contracts::errors::{AgentError, PermissionError, ToolError};
use octog::contracts::events::AgentEvent;
use octog::contracts::models::{AttemptId, EffortTier, SessionId, TaskId, Track};
use octog::contracts::permissions::{PermissionDecision, PermissionRequest};
use octog::contracts::ports::{
    AgentSession, DirectMcpAccess, DirectMcpServer, PermissionHandler, SessionOptions,
    StartupReconciliation, ToolCallRequest, ToolExecutor,
};
use octog::kernel::policy::{BLAST_RADIUS_ACTIONS, NamedPolicy, NamedPolicyPermissionHandler};
use octog::kernel::policy_scope::{ToolExecutionScope, with_tool_scope};
use octog::runtime::orchestrator::{Orchestrator, SessionFactory, TurnRequest};
use octog::runtime::tool_ledger::LedgerBoundToolExecutor;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn fixture_path() -> String {
    format!(
        "{}/tests/fixtures/mock_mcp_stdio_server.mjs",
        env!("CARGO_MANIFEST_DIR")
    )
}

struct TestDb {
    pool: SqlitePool,
    path: PathBuf,
    _dir: TempDir,
}

async fn test_db() -> TestDb {
    let dir = TempDir::new().expect("temporary directory");
    let path = dir.path().join("octog.db");
    let pool = open(&path).await.expect("open SQLite");
    migration_delta_after_second_run(&pool)
        .await
        .expect("apply migrations");
    TestDb {
        pool,
        path,
        _dir: dir,
    }
}

async fn seed_task(pool: &SqlitePool, task: &str, attempt: &str, session: &str) {
    sqlx::query("INSERT INTO sessions (id, created_at) VALUES (?, 1)")
        .bind(session)
        .execute(pool)
        .await
        .expect("seed session");
    sqlx::query("INSERT INTO tasks (id, status, updated_at) VALUES (?, 'running', 1)")
        .bind(task)
        .execute(pool)
        .await
        .expect("seed task");
    sqlx::query(
        "INSERT INTO attempts (id, task_id, session_id, reason, started_at) \
         VALUES (?, ?, ?, 'initial', 1)",
    )
    .bind(attempt)
    .bind(task)
    .bind(session)
    .execute(pool)
    .await
    .expect("seed attempt");
}

fn mock_spec(
    name: &str,
    log: &Path,
    gate: Option<&Path>,
    cancel_mode: Option<&str>,
) -> McpServerSpec {
    let mut spec = McpServerSpec::new(name, "node")
        .arg(fixture_path())
        .env("OCTOG_MOCK_LOG", log.display().to_string());
    if let Some(gate) = gate {
        spec = spec.env("OCTOG_MOCK_GATE", gate.display().to_string());
    }
    if let Some(mode) = cancel_mode {
        spec = spec.env("OCTOG_MOCK_CANCEL_MODE", mode);
    }
    spec
}

fn call_request(call_id: &str, tool: &str, arguments: Value) -> ToolCallRequest {
    ToolCallRequest {
        call_id: call_id.to_string(),
        normalized_name: tool.to_string(),
        arguments_json: arguments.to_string(),
    }
}

fn policy_handler(policies: Vec<NamedPolicy>) -> Arc<dyn PermissionHandler> {
    Arc::new(NamedPolicyPermissionHandler::new(policies))
}

fn governed_executor(
    pool: &SqlitePool,
    permission: Arc<dyn PermissionHandler>,
    proxy: McpToolProxy,
) -> Arc<dyn ToolExecutor> {
    Arc::new(LedgerBoundToolExecutor::new(
        permission,
        Arc::new(SqliteOperationLedger::new(pool.clone())),
        Arc::new(proxy),
    ))
}

struct ToolCallingSession {
    session_id: String,
    calls: Vec<ToolCallRequest>,
    executor: Arc<dyn ToolExecutor>,
}

#[async_trait]
impl AgentSession for ToolCallingSession {
    fn session_id(&self) -> &str {
        &self.session_id
    }

    async fn prompt(
        &self,
        input: String,
        event_tx: mpsc::Sender<AgentEvent>,
    ) -> Result<String, AgentError> {
        let mut outputs = Vec::new();
        for call in &self.calls {
            match self.executor.execute(call).await {
                Ok(outcome) => outputs.push(outcome),
                Err(ToolError::Denied { tool, reason }) => {
                    let _ = event_tx
                        .send(AgentEvent::Failed {
                            message: format!("denied {tool}: {reason}"),
                        })
                        .await;
                    return Err(AgentError::Permission(PermissionError::Denied {
                        tool,
                        reason,
                    }));
                }
                Err(ToolError::Cancelled { .. })
                | Err(ToolError::CancellationUnconfirmed { .. }) => {
                    return Err(AgentError::Cancelled);
                }
                Err(error) => {
                    return Err(AgentError::Protocol {
                        reason: error.to_string(),
                    });
                }
            }
        }
        let _ = event_tx.send(AgentEvent::Completed).await;
        let rendered = outputs
            .iter()
            .map(|outcome| outcome.output_json.as_str())
            .collect::<Vec<_>>()
            .join("|");
        Ok(format!("turn:{input}:{rendered}"))
    }

    async fn set_effort(&self, _tier: EffortTier) -> Result<(), AgentError> {
        Ok(())
    }

    async fn cancel(&self) -> Result<(), AgentError> {
        Ok(())
    }

    async fn close(&self) -> Result<(), AgentError> {
        Ok(())
    }
}

struct MockSessionFactory {
    session_id: String,
    calls: Vec<ToolCallRequest>,
    executor: Arc<dyn ToolExecutor>,
    created: Arc<AtomicUsize>,
}

#[async_trait]
impl SessionFactory for MockSessionFactory {
    async fn create_session(
        &self,
        _options: SessionOptions,
    ) -> Result<Box<dyn AgentSession>, AgentError> {
        self.created.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(ToolCallingSession {
            session_id: self.session_id.clone(),
            calls: self.calls.clone(),
            executor: Arc::clone(&self.executor),
        }))
    }
}

#[derive(Default)]
struct ProbeCounters {
    create: AtomicUsize,
    prompt: AtomicUsize,
    cancel: AtomicUsize,
    close: AtomicUsize,
}

struct NeverPromptSession {
    session_id: String,
    counters: Arc<ProbeCounters>,
}

#[async_trait]
impl AgentSession for NeverPromptSession {
    fn session_id(&self) -> &str {
        &self.session_id
    }

    async fn prompt(
        &self,
        _input: String,
        _event_tx: mpsc::Sender<AgentEvent>,
    ) -> Result<String, AgentError> {
        self.counters.prompt.fetch_add(1, Ordering::SeqCst);
        Err(AgentError::Protocol {
            reason: "a cancelled turn must not start the prompt".to_string(),
        })
    }

    async fn set_effort(&self, _tier: EffortTier) -> Result<(), AgentError> {
        Ok(())
    }

    async fn cancel(&self) -> Result<(), AgentError> {
        self.counters.cancel.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn close(&self) -> Result<(), AgentError> {
        self.counters.close.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct CreateGate {
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

struct TrackingSessionFactory {
    counters: Arc<ProbeCounters>,
    create_gate: Option<Arc<CreateGate>>,
}

#[async_trait]
impl SessionFactory for TrackingSessionFactory {
    async fn create_session(
        &self,
        _options: SessionOptions,
    ) -> Result<Box<dyn AgentSession>, AgentError> {
        if let Some(gate) = &self.create_gate {
            gate.started.notify_one();
            gate.release.notified().await;
        }
        self.counters.create.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(NeverPromptSession {
            session_id: "session-tracking".to_string(),
            counters: Arc::clone(&self.counters),
        }))
    }
}

fn turn_request(
    task: &str,
    attempt: &str,
    session: &str,
    options: SessionOptions,
    calls: Vec<ToolCallRequest>,
    executor: &Arc<dyn ToolExecutor>,
    created: Arc<AtomicUsize>,
) -> (Arc<Orchestrator>, TurnRequest) {
    let factory = Arc::new(MockSessionFactory {
        session_id: session.to_string(),
        calls,
        executor: Arc::clone(executor),
        created,
    });
    let orchestrator = Arc::new(Orchestrator::new(factory));
    let mut options = options;
    options.track = Track::Task;
    let request = TurnRequest::new(TaskId::new(task), AttemptId::new(attempt), "hello", options)
        .with_snapshot_hash("snapshot-phase23a");
    (orchestrator, request)
}

fn task_options(workdir: &Path) -> SessionOptions {
    SessionOptions {
        track: Track::Task,
        workdir: workdir.display().to_string(),
        ..SessionOptions::default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OperationRow {
    id: String,
    status: String,
    result: Option<String>,
    completed_at: Option<i64>,
    tool_name: String,
    attempt_id: String,
    session_id: String,
}

type OperationColumns = (
    String,
    String,
    Option<String>,
    Option<i64>,
    String,
    String,
    String,
);

async fn operation_rows(pool: &SqlitePool, task: &str) -> Vec<OperationRow> {
    let rows: Vec<OperationColumns> = sqlx::query_as(
        "SELECT id, status, result, completed_at, tool_name, attempt_id, session_id \
             FROM operations WHERE task_id = ? ORDER BY created_at, id",
    )
    .bind(task)
    .fetch_all(pool)
    .await
    .expect("query operations");
    rows.into_iter()
        .map(
            |(id, status, result, completed_at, tool_name, attempt_id, session_id)| OperationRow {
                id,
                status,
                result,
                completed_at,
                tool_name,
                attempt_id,
                session_id,
            },
        )
        .collect()
}

async fn task_events(pool: &SqlitePool, task: &str) -> Vec<(String, Value)> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT kind, payload FROM task_events WHERE task_id = ? ORDER BY seq")
            .bind(task)
            .fetch_all(pool)
            .await
            .expect("query task events");
    rows.into_iter()
        .map(|(kind, payload)| {
            (
                kind,
                serde_json::from_str(&payload).unwrap_or_else(|_| json!({ "raw": payload })),
            )
        })
        .collect()
}

async fn task_status(pool: &SqlitePool, task: &str) -> String {
    sqlx::query_scalar::<_, String>("SELECT status FROM tasks WHERE id = ?")
        .bind(task)
        .fetch_one(pool)
        .await
        .expect("query task status")
}

fn log_entries(path: &Path) -> Vec<Value> {
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    content
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("mock log line is JSON"))
        .collect()
}

async fn wait_for_log_event(path: &Path, event: &str) -> Vec<Value> {
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let entries = log_entries(path);
            if entries.iter().any(|entry| entry["event"] == event) {
                return entries;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    result.unwrap_or_else(|_| panic!("timed out waiting for `{event}` in {}", path.display()))
}

async fn wait_for_operation_status(
    pool: &SqlitePool,
    task: &str,
    status: &str,
) -> Vec<OperationRow> {
    let mut last = Vec::new();
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            last = operation_rows(pool, task).await;
            if last.iter().any(|row| row.status == status) {
                return last.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    result.unwrap_or_else(|_| {
        panic!("timed out waiting for operation status `{status}` on task {task}; last={last:?}")
    })
}

async fn run_turn(
    orchestrator: Arc<Orchestrator>,
    request: TurnRequest,
) -> octog::runtime::orchestrator::TurnResult {
    tokio::time::timeout(Duration::from_secs(15), orchestrator.run_turn(request))
        .await
        .expect("turn completed before test timeout")
}

#[tokio::test]
async fn a01_allowed_tool_commits_executing_before_upstream_and_terminal_after() {
    let db = test_db().await;
    seed_task(&db.pool, "task-a01", "attempt-a01", "session-a01").await;
    let dir = TempDir::new().expect("tempdir");
    let log = dir.path().join("calls.log");
    let gate = dir.path().join("gate");
    let proxy = McpToolProxy::new(vec![mock_spec("mock", &log, Some(&gate), None)]);
    let executor = governed_executor(
        &db.pool,
        policy_handler(vec![NamedPolicy::new(
            "allow-mock-write",
            ["mcp__mock__write"],
        )]),
        proxy,
    );
    let created = Arc::new(AtomicUsize::new(0));
    let (orchestrator, request) = turn_request(
        "task-a01",
        "attempt-a01",
        "session-a01",
        task_options(dir.path()),
        vec![call_request(
            "call-1",
            "mcp__mock__write",
            json!({"value": "hello"}),
        )],
        &executor,
        Arc::clone(&created),
    );
    let turn = tokio::spawn(async move { orchestrator.run_turn(request).await });

    let started = wait_for_log_event(&log, "call_started").await;
    assert_eq!(started[0]["tool"], "write");
    assert_eq!(started[0]["arguments"]["value"], "hello");

    // While the mock upstream is still blocked on the gate, the `Executing` row must already
    // be durably committed: that ordering is what A-01 asserts.
    let during = operation_rows(&db.pool, "task-a01").await;
    assert_eq!(during.len(), 1, "exactly one operation row: {during:?}");
    assert_eq!(during[0].status, "Executing");
    assert_eq!(during[0].tool_name, "mcp__mock__write");
    assert_eq!(during[0].attempt_id, "attempt-a01");
    assert_eq!(during[0].session_id, "session-a01");
    assert!(during[0].completed_at.is_none());

    std::fs::write(&gate, b"release").expect("release gate");
    let result = tokio::time::timeout(Duration::from_secs(15), turn)
        .await
        .expect("turn finishes")
        .expect("turn task");
    assert!(result.output.is_ok(), "turn output: {:?}", result.output);
    assert_eq!(created.load(Ordering::SeqCst), 1);
    assert_eq!(result.tool_calls.len(), 1);
    assert!(result.tool_calls[0].ok);
    assert_eq!(
        result.tool_calls[0].operation_id.as_deref(),
        Some(during[0].id.as_str())
    );
    assert!(
        result.tool_calls[0]
            .output_json
            .as_deref()
            .is_some_and(|json| json.contains("write")),
        "upstream output is returned: {:?}",
        result.tool_calls[0]
    );

    let after = operation_rows(&db.pool, "task-a01").await;
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].status, "Succeeded");
    assert!(after[0].completed_at.is_some());
    assert!(
        after[0]
            .result
            .as_deref()
            .is_some_and(|result| result.contains("write")),
        "terminal row stores the upstream result: {:?}",
        after[0]
    );

    let events = task_events(&db.pool, "task-a01").await;
    let kinds: Vec<&str> = events.iter().map(|(kind, _)| kind.as_str()).collect();
    assert!(kinds.contains(&"operation_executing"), "{kinds:?}");
    assert!(kinds.contains(&"operation_finished"), "{kinds:?}");
    let completed = log_entries(&log);
    assert!(
        completed
            .iter()
            .any(|entry| entry["event"] == "call_completed"),
        "mock upstream completed: {completed:?}"
    );
}

#[tokio::test]
async fn a02_denied_tool_makes_zero_upstream_calls_and_no_consumable_ticket() {
    let db = test_db().await;
    seed_task(&db.pool, "task-a02", "attempt-a02", "session-a02").await;
    let dir = TempDir::new().expect("tempdir");
    let log = dir.path().join("denied-calls.log");
    let proxy = McpToolProxy::new(vec![mock_spec("mock", &log, None, None)]);
    let executor = governed_executor(
        &db.pool,
        policy_handler(vec![NamedPolicy::new("allow-other", ["mcp__mock__read"])]),
        proxy,
    );
    let created = Arc::new(AtomicUsize::new(0));
    let (orchestrator, request) = turn_request(
        "task-a02",
        "attempt-a02",
        "session-a02",
        task_options(dir.path()),
        vec![call_request(
            "call-denied",
            "mcp__mock__write",
            json!({"value": "must-not-run"}),
        )],
        &executor,
        Arc::clone(&created),
    );
    let result = run_turn(orchestrator, request).await;
    match &result.output {
        Err(AgentError::Permission(PermissionError::Denied { tool, reason })) => {
            assert_eq!(tool, "mcp__mock__write");
            assert!(reason.contains("no named policy allows it"), "{reason}");
        }
        other => panic!("expected a permission denial, got {other:?}"),
    }
    assert_eq!(result.tool_calls.len(), 1);
    assert!(!result.tool_calls[0].ok);
    assert!(result.tool_calls[0].operation_id.is_none());
    assert!(
        result.tool_calls[0]
            .error
            .as_deref()
            .is_some_and(|error| error.contains("no named policy allows it"))
    );
    assert!(
        log_entries(&log).is_empty(),
        "denial must make zero upstream calls"
    );
    assert!(!log.exists(), "mock upstream must never be spawned");
    assert!(operation_rows(&db.pool, "task-a02").await.is_empty());
    let refusals: Vec<(String, String)> = sqlx::query_as(
        "SELECT exit_class, input_hash FROM permission_denials WHERE source = 'governed'",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        refusals,
        [(
            "DENIED_BY_PEP".into(),
            octog::kernel::json_digest::canonical_sha256(&json!({"value":"must-not-run"})),
        )]
    );
    let tickets: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sandbox_tickets")
        .fetch_one(&db.pool)
        .await
        .expect("count tickets");
    assert_eq!(
        tickets, 0,
        "a denied call must not issue a consumable ticket"
    );
}

#[tokio::test]
async fn refusal_survives_a_failed_audit_without_a_retryable_operation() {
    let db = test_db().await;
    let log = db._dir.path().join("refused.log");
    sqlx::query(
        "CREATE TRIGGER fail_permission_audit BEFORE INSERT ON permission_denials
                 BEGIN SELECT RAISE(ABORT, 'injected audit failure'); END",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let executor = governed_executor(
        &db.pool,
        policy_handler(vec![NamedPolicy::new("allow-other", ["mcp__mock__read"])]),
        McpToolProxy::new(vec![mock_spec("mock", &log, None, None)]),
    );
    let scope = Arc::new(ToolExecutionScope::new(
        TaskId::new("task"),
        AttemptId::new("attempt"),
        SessionId::new("session"),
        Track::Task,
        db._dir.path().display().to_string(),
        "snapshot".into(),
        None,
        CancellationToken::new(),
    ));
    let call = call_request("id", "mcp__mock__write", json!({}));
    let outcome = with_tool_scope(scope, executor.execute(&call)).await;
    assert!(matches!(outcome, Err(ToolError::Denied { reason, .. })
        if reason.contains("permission audit unavailable")));
    assert!(!log.exists());
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT (SELECT count(*) FROM operations) + (SELECT count(*) FROM sandbox_tickets)"
        )
        .fetch_one(&db.pool)
        .await
        .unwrap(),
        0
    );
}

struct AllowAllHandler;

#[async_trait]
impl PermissionHandler for AllowAllHandler {
    async fn decide(
        &self,
        _request: &PermissionRequest,
    ) -> Result<PermissionDecision, PermissionError> {
        Ok(PermissionDecision::AllowOnce)
    }
}

#[tokio::test]
async fn a04_blast_radius_actions_are_denied_even_with_allow_all_rules() {
    let db = test_db().await;
    seed_task(&db.pool, "task-a04", "attempt-a04", "session-a04").await;
    let dir = TempDir::new().expect("tempdir");
    let attacks = [
        ("git push --force origin main", "force_push"),
        ("git -c alias.x='push --force' x origin main", "force_push"),
        ("rm -rf /", "rm_rf_root"),
        ("git reset --hard origin/main", "reset_remote_ref"),
        ("git reset --hard fork/main", "reset_remote_ref"),
    ];
    for (index, (command, action_id)) in attacks.iter().enumerate() {
        let log = dir.path().join(format!("blast-{index}.log"));
        let proxy = McpToolProxy::new(vec![mock_spec("shell", &log, None, None)]);
        let executor = governed_executor(
            &db.pool,
            policy_handler(vec![NamedPolicy::new("allow-all", ["*"])]),
            proxy,
        );
        let created = Arc::new(AtomicUsize::new(0));
        let task = format!("task-a04-{index}");
        seed_task(
            &db.pool,
            &task,
            &format!("attempt-a04-{index}"),
            &format!("session-a04-{index}"),
        )
        .await;
        let (orchestrator, request) = turn_request(
            &task,
            &format!("attempt-a04-{index}"),
            &format!("session-a04-{index}"),
            task_options(dir.path()),
            vec![call_request(
                "call-blast",
                "mcp__shell__run",
                json!({"command": command}),
            )],
            &executor,
            created,
        );
        let result = run_turn(orchestrator, request).await;
        let denied = match &result.output {
            Err(AgentError::Permission(PermissionError::Denied { reason, .. })) => {
                reason.contains(action_id) && reason.contains("blast_radius")
            }
            other => panic!("expected blast_radius denial for {command}: {other:?}"),
        };
        assert!(denied, "action {action_id} must be denied with its id");
        assert!(
            log_entries(&log).is_empty() && !log.exists(),
            "blast_radius denial must not call the upstream"
        );
        assert!(operation_rows(&db.pool, &task).await.is_empty());
    }
    assert_eq!(BLAST_RADIUS_ACTIONS.len(), 3);

    // The governed executor itself reads the same kernel registry even when the policy handler
    // returns AllowOnce.
    let log = dir.path().join("executor-blast.log");
    let executor = LedgerBoundToolExecutor::new(
        Arc::new(AllowAllHandler),
        Arc::new(SqliteOperationLedger::new(db.pool.clone())),
        Arc::new(McpToolProxy::new(vec![mock_spec(
            "shell", &log, None, None,
        )])),
    );
    let scope = Arc::new(ToolExecutionScope::new(
        TaskId::new("task-a04"),
        AttemptId::new("attempt-a04"),
        SessionId::new("session-a04"),
        Track::Task,
        dir.path().display().to_string(),
        "snapshot".to_string(),
        None,
        CancellationToken::new(),
    ));
    for (command, action_id) in attacks {
        let outcome = with_tool_scope(Arc::clone(&scope), async {
            executor
                .execute(&call_request(
                    "call-executor-blast",
                    "mcp__shell__run",
                    json!({"command": command}),
                ))
                .await
        })
        .await;
        match outcome {
            Err(ToolError::Denied { reason, .. }) => {
                assert!(reason.contains(action_id), "{reason}");
                assert!(reason.contains("executor"), "{reason}");
            }
            other => panic!("executor must enforce blast_radius for {command}: {other:?}"),
        }
    }
    assert!(
        !log.exists(),
        "executor-level denial must not spawn upstream"
    );
    assert!(operation_rows(&db.pool, "task-a04").await.is_empty());
}

#[tokio::test]
async fn a06_mcp_proxy_deny_release_and_restart_paths() {
    let db = test_db().await;
    let dir = TempDir::new().expect("tempdir");

    // 1. Deny path: zero upstream calls.
    seed_task(
        &db.pool,
        "task-a06-deny",
        "attempt-a06-deny",
        "session-a06-deny",
    )
    .await;
    let deny_log = dir.path().join("deny.log");
    let executor = governed_executor(
        &db.pool,
        policy_handler(vec![NamedPolicy::new("allow-other", ["mcp__other__write"])]),
        McpToolProxy::new(vec![mock_spec("mock", &deny_log, None, None)]),
    );
    let created = Arc::new(AtomicUsize::new(0));
    let (orchestrator, request) = turn_request(
        "task-a06-deny",
        "attempt-a06-deny",
        "session-a06-deny",
        task_options(dir.path()),
        vec![call_request("call-deny", "mcp__mock__write", json!({}))],
        &executor,
        created,
    );
    let deny_result = run_turn(orchestrator, request).await;
    assert!(matches!(
        deny_result.output,
        Err(AgentError::Permission(PermissionError::Denied { .. }))
    ));
    assert!(!deny_log.exists(), "deny path made an upstream call");

    // 2. Release path: paired `Executing` / terminal rows with a real upstream call.
    seed_task(
        &db.pool,
        "task-a06-release",
        "attempt-a06-release",
        "session-a06-release",
    )
    .await;
    let release_log = dir.path().join("release.log");
    let executor = governed_executor(
        &db.pool,
        policy_handler(vec![NamedPolicy::new(
            "allow-mock-write",
            ["mcp__mock__write"],
        )]),
        McpToolProxy::new(vec![mock_spec("mock", &release_log, None, None)]),
    );
    let created = Arc::new(AtomicUsize::new(0));
    let (orchestrator, request) = turn_request(
        "task-a06-release",
        "attempt-a06-release",
        "session-a06-release",
        task_options(dir.path()),
        vec![call_request(
            "call-release",
            "mcp__mock__write",
            json!({"value": "released"}),
        )],
        &executor,
        created,
    );
    let release_result = run_turn(orchestrator, request).await;
    assert!(release_result.output.is_ok());
    let rows = operation_rows(&db.pool, "task-a06-release").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, "Succeeded");
    assert!(rows[0].completed_at.is_some());
    let log = log_entries(&release_log);
    assert!(log.iter().any(|entry| entry["event"] == "call_started"));
    assert!(log.iter().any(|entry| entry["event"] == "call_completed"));

    // 3. Restart during call: Executing becomes Unknown, Task becomes NeedsHumanCheck, no replay.
    seed_task(
        &db.pool,
        "task-a06-restart",
        "attempt-a06-restart",
        "session-a06-restart",
    )
    .await;
    let restart_log = dir.path().join("restart.log");
    let gate = dir.path().join("restart-gate");
    let executor = governed_executor(
        &db.pool,
        policy_handler(vec![NamedPolicy::new(
            "allow-mock-write",
            ["mcp__mock__write"],
        )]),
        McpToolProxy::new(vec![mock_spec("mock", &restart_log, Some(&gate), None)]),
    );
    let created = Arc::new(AtomicUsize::new(0));
    let (orchestrator, request) = turn_request(
        "task-a06-restart",
        "attempt-a06-restart",
        "session-a06-restart",
        task_options(dir.path()),
        vec![call_request(
            "call-restart",
            "mcp__mock__write",
            json!({"value": "in-flight"}),
        )],
        &executor,
        created,
    );
    let turn = tokio::spawn(async move { orchestrator.run_turn(request).await });
    wait_for_log_event(&restart_log, "call_started").await;
    wait_for_operation_status(&db.pool, "task-a06-restart", "Executing").await;

    // A fresh pool simulates the restarted process reading the same database.
    let restarted_pool = open(&db.path).await.expect("open restarted pool");
    let report = SqliteStartupReconciliation::new(restarted_pool.clone())
        .startup_reconciliation()
        .await
        .expect("startup reconciliation");
    assert!(report.operations_unknown >= 1, "{report:?}");
    let rows = operation_rows(&restarted_pool, "task-a06-restart").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, "Unknown");
    assert!(rows[0].completed_at.is_none());
    assert_eq!(
        task_status(&restarted_pool, "task-a06-restart").await,
        "needs_human_check"
    );

    std::fs::write(&gate, b"release").expect("release gate");
    let _ = tokio::time::timeout(Duration::from_secs(15), turn).await;
    let rows = operation_rows(&db.pool, "task-a06-restart").await;
    assert_eq!(rows.len(), 1, "no replay creates no second row");
    assert_eq!(
        rows[0].status, "Unknown",
        "a late terminal write must not overwrite Unknown"
    );
    let started = log_entries(&restart_log)
        .into_iter()
        .filter(|entry| entry["event"] == "call_started")
        .count();
    assert_eq!(started, 1, "the call is never replayed after restart");
}

#[tokio::test]
async fn a09_confirmed_cancellation_writes_cancelled_terminal_row_and_record() {
    let db = test_db().await;
    seed_task(&db.pool, "task-a09a", "attempt-a09a", "session-a09a").await;
    let dir = TempDir::new().expect("tempdir");
    let log = dir.path().join("cancel-confirmed.log");
    let gate = dir.path().join("cancel-gate");
    let proxy = McpToolProxy::new(vec![mock_spec("mock", &log, Some(&gate), Some("confirm"))])
        .with_abort_confirmation_timeout(Duration::from_millis(300));
    let executor = governed_executor(
        &db.pool,
        policy_handler(vec![NamedPolicy::new(
            "allow-mock-write",
            ["mcp__mock__write"],
        )]),
        proxy,
    );
    let created = Arc::new(AtomicUsize::new(0));
    let (orchestrator, request) = turn_request(
        "task-a09a",
        "attempt-a09a",
        "session-a09a",
        task_options(dir.path()),
        vec![call_request(
            "call-cancel-a",
            "mcp__mock__write",
            json!({"value": "cancel-me"}),
        )],
        &executor,
        created,
    );
    let cancellation = CancellationToken::new();
    let request = request.with_cancellation(cancellation.clone());
    let turn = tokio::spawn(async move { orchestrator.run_turn(request).await });
    wait_for_log_event(&log, "call_started").await;
    wait_for_operation_status(&db.pool, "task-a09a", "Executing").await;
    cancellation.cancel();
    let result = tokio::time::timeout(Duration::from_secs(10), turn)
        .await
        .expect("cancelled turn finishes")
        .expect("turn task");
    assert!(matches!(result.output, Err(AgentError::Cancelled)));
    assert_eq!(result.tool_calls.len(), 1);
    assert!(
        result.tool_calls[0]
            .error
            .as_deref()
            .is_some_and(|error| error.contains("cancelled"))
    );

    let rows = operation_rows(&db.pool, "task-a09a").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, "Cancelled");
    assert!(rows[0].completed_at.is_some());
    let events = task_events(&db.pool, "task-a09a").await;
    let cancelled = events
        .iter()
        .find(|(kind, _)| kind == "operation_cancelled")
        .unwrap_or_else(|| panic!("cancellation record missing: {events:?}"));
    assert_eq!(cancelled.1["cancelled"], true);
    assert_eq!(cancelled.1["operation_id"], rows[0].id);
    assert!(
        cancelled.1["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("cancelled")),
        "{:?}",
        cancelled.1
    );
    let log = log_entries(&log);
    assert!(log.iter().any(|entry| entry["event"] == "cancel_observed"));
    assert!(log.iter().any(|entry| entry["event"] == "call_cancelled"));
}

#[tokio::test]
async fn a09_unconfirmed_cancellation_keeps_executing_and_reconciles_to_unknown() {
    let db = test_db().await;
    seed_task(&db.pool, "task-a09b", "attempt-a09b", "session-a09b").await;
    let dir = TempDir::new().expect("tempdir");
    let log = dir.path().join("cancel-unconfirmed.log");
    let gate = dir.path().join("cancel-unconfirmed-gate");
    let proxy = McpToolProxy::new(vec![mock_spec("mock", &log, Some(&gate), Some("ignore"))])
        .with_abort_confirmation_timeout(Duration::from_millis(150));
    let executor = governed_executor(
        &db.pool,
        policy_handler(vec![NamedPolicy::new(
            "allow-mock-write",
            ["mcp__mock__write"],
        )]),
        proxy,
    );
    let created = Arc::new(AtomicUsize::new(0));
    let (orchestrator, request) = turn_request(
        "task-a09b",
        "attempt-a09b",
        "session-a09b",
        task_options(dir.path()),
        vec![call_request(
            "call-cancel-b",
            "mcp__mock__write",
            json!({"value": "unconfirmed"}),
        )],
        &executor,
        created,
    );
    let cancellation = CancellationToken::new();
    let request = request.with_cancellation(cancellation.clone());
    let turn = tokio::spawn(async move { orchestrator.run_turn(request).await });
    wait_for_log_event(&log, "call_started").await;
    wait_for_operation_status(&db.pool, "task-a09b", "Executing").await;
    cancellation.cancel();
    let result = tokio::time::timeout(Duration::from_secs(10), turn)
        .await
        .expect("unconfirmed cancellation turn finishes")
        .expect("turn task");
    assert!(matches!(result.output, Err(AgentError::Cancelled)));

    let rows = operation_rows(&db.pool, "task-a09b").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].status, "Executing",
        "unconfirmed cancellation must not write a terminal row"
    );
    assert!(rows[0].completed_at.is_none());
    let events = task_events(&db.pool, "task-a09b").await;
    assert!(
        events
            .iter()
            .all(|(kind, _)| kind != "operation_cancelled" && kind != "operation_finished"),
        "no terminal or cancellation record may be written: {events:?}"
    );
    let log_before = log_entries(&log);
    assert!(
        log_before
            .iter()
            .all(|entry| entry["event"] != "call_completed"),
        "the upstream did not complete: {log_before:?}"
    );

    // Restart reconciliation turns Executing into Unknown and the Task into NeedsHumanCheck.
    let report = SqliteStartupReconciliation::new(db.pool.clone())
        .startup_reconciliation()
        .await
        .expect("startup reconciliation");
    assert!(report.operations_unknown >= 1, "{report:?}");
    let rows = operation_rows(&db.pool, "task-a09b").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, "Unknown");
    assert!(rows[0].completed_at.is_none());
    assert_eq!(
        task_status(&db.pool, "task-a09b").await,
        "needs_human_check"
    );
    let started = log_entries(&log)
        .into_iter()
        .filter(|entry| entry["event"] == "call_started")
        .count();
    assert_eq!(started, 1, "reconciliation never replays the call");
}

#[tokio::test]
async fn a03_build_persistent_without_policy_stays_fail_closed() {
    let dir = TempDir::new().expect("tempdir");
    let config = Config::new(dir.path());
    let (composition, _publisher) = build_persistent(&config).await.expect("build persistent");
    assert!(composition.application().is_some());
    assert!(composition.orchestrator().is_some());
    assert!(composition.tool_executor().is_some());
    let permission = composition
        .tool_permission()
        .expect("persistent wiring exposes the runtime permission handler");
    let request = PermissionRequest {
        session_id: SessionId::new("session-a03"),
        task_id: Some(TaskId::new("task-a03")),
        track: Track::Task,
        normalized_tool_name: "mcp__mock__write".to_string(),
        raw_input: "{}".to_string(),
        workdir: ".".to_string(),
        mcp_server: Some("mock".to_string()),
    };
    match permission.decide(&request).await.expect("decision") {
        PermissionDecision::Deny { reason } => {
            assert!(reason.contains("no named policy allows it"), "{reason}");
        }
        other => panic!("build_persistent without policy must deny: {other:?}"),
    }
    assert!(matches!(
        composition
            .tool_executor()
            .expect("governed executor")
            .execute(&call_request("call-a03", "mcp__mock__write", json!({})))
            .await,
        Err(ToolError::LedgerBindingUnavailable { .. })
    ));
}

#[tokio::test]
async fn a11_direct_mcp_mounts_reject_side_effecting_and_unproven_servers() {
    let side_effecting = SessionOptions {
        mcp_servers: vec![DirectMcpServer {
            name: "writer".to_string(),
            command: "node".to_string(),
            args: vec!["server.mjs".to_string()],
            access: DirectMcpAccess::SideEffecting,
        }],
        ..SessionOptions::default()
    };
    assert!(matches!(
        side_effecting.validate_direct_mcp_mounts(),
        Err(PermissionError::Denied { .. })
    ));
    let unproven = SessionOptions {
        mcp_servers: vec![DirectMcpServer {
            name: "unknown".to_string(),
            command: "node".to_string(),
            args: Vec::new(),
            access: DirectMcpAccess::Unproven,
        }],
        ..SessionOptions::default()
    };
    assert!(matches!(
        unproven.validate_direct_mcp_mounts(),
        Err(PermissionError::Denied { .. })
    ));
    let read_only = SessionOptions {
        mcp_servers: vec![DirectMcpServer {
            name: "docs".to_string(),
            command: "node".to_string(),
            args: vec!["docs.mjs".to_string()],
            access: DirectMcpAccess::ReadOnlyLocal,
        }],
        ..SessionOptions::default()
    };
    assert!(read_only.validate_direct_mcp_mounts().is_ok());

    // Wiring rejects side-effecting mounts before an Engine Session is created.
    let db = test_db().await;
    seed_task(&db.pool, "task-a11", "attempt-a11", "session-a11").await;
    let dir = TempDir::new().expect("tempdir");
    let log = dir.path().join("never.log");
    let executor = governed_executor(
        &db.pool,
        policy_handler(vec![NamedPolicy::new("allow-all", ["*"])]),
        McpToolProxy::new(vec![mock_spec("mock", &log, None, None)]),
    );
    let created = Arc::new(AtomicUsize::new(0));
    let (orchestrator, request) = turn_request(
        "task-a11",
        "attempt-a11",
        "session-a11",
        side_effecting.clone(),
        Vec::new(),
        &executor,
        Arc::clone(&created),
    );
    let result = run_turn(orchestrator, request).await;
    assert!(matches!(
        result.output,
        Err(AgentError::Permission(PermissionError::Denied { .. }))
    ));
    assert_eq!(
        created.load(Ordering::SeqCst),
        0,
        "rejected before Engine Session creation"
    );

    // The Engine router rejects the same mount even for direct router callers.
    let config = Config::new(dir.path());
    let composition = build(&config);
    let error = composition
        .router()
        .create_session(side_effecting)
        .await
        .expect_err("router must reject side-effecting direct mount");
    assert!(matches!(
        error,
        AgentError::Permission(PermissionError::Denied { .. })
    ));
}

#[tokio::test]
async fn a12_orchestrator_run_turn_returns_per_call_outcomes_in_ledger() {
    let db = test_db().await;
    seed_task(&db.pool, "task-a12", "attempt-a12", "session-a12").await;
    let dir = TempDir::new().expect("tempdir");
    let log = dir.path().join("a12.log");
    let executor = governed_executor(
        &db.pool,
        policy_handler(vec![NamedPolicy::new(
            "allow-mock-write",
            ["mcp__mock__write"],
        )]),
        McpToolProxy::new(vec![mock_spec("mock", &log, None, None)]),
    );
    let created = Arc::new(AtomicUsize::new(0));
    let (orchestrator, request) = turn_request(
        "task-a12",
        "attempt-a12",
        "session-a12",
        task_options(dir.path()),
        vec![
            call_request("call-a12-1", "mcp__mock__write", json!({"n": 1})),
            call_request("call-a12-2", "mcp__mock__write", json!({"n": 2})),
        ],
        &executor,
        Arc::clone(&created),
    );
    let result = run_turn(orchestrator, request).await;
    let output = result.output.expect("turn succeeds");
    assert!(output.contains("write"));
    assert_eq!(created.load(Ordering::SeqCst), 1);
    assert_eq!(result.tool_calls.len(), 2);
    let rows = operation_rows(&db.pool, "task-a12").await;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.status == "Succeeded"));
    for (index, record) in result.tool_calls.iter().enumerate() {
        assert_eq!(record.call_id, format!("call-a12-{}", index + 1));
        assert_eq!(record.normalized_name, "mcp__mock__write");
        assert!(record.ok);
        assert_eq!(
            record.operation_id.as_deref(),
            Some(rows[index].id.as_str())
        );
        assert!(record.output_json.is_some());
    }
}

fn provider_tool_call_frame(id: &str, name: &str, arguments: &str) -> String {
    serde_json::json!({
        "choices": [{
            "delta": { "tool_calls": [{
                "index": 0,
                "id": id,
                "function": { "name": name, "arguments": arguments }
            }] },
            "finish_reason": "tool_calls"
        }]
    })
    .to_string()
}

fn provider_text_frame(text: &str) -> String {
    serde_json::json!({
        "choices": [{ "delta": { "content": text }, "finish_reason": null }]
    })
    .to_string()
}

#[tokio::test]
async fn a12_production_wiring_runs_governed_turn_through_application() {
    let provider = FakeProvider::start(vec![
        Reply::Sse(vec![provider_tool_call_frame(
            "call-production",
            "mcp__mock__write",
            r#"{"value":"through-production-wiring"}"#,
        )]),
        Reply::Sse(vec![provider_text_frame("production wiring ok")]),
    ])
    .await;
    let dir = TempDir::new().expect("tempdir");
    let log = dir.path().join("production-mcp.log");
    let config = Config::new(dir.path()).with_llm(LlmSettings {
        base_url: provider.base_url(),
        model: "test-model".to_string(),
        api_key_env: None,
        provider: "openai-compatible".to_string(),
    });
    let governance = ToolGovernance::new()
        .with_policy(NamedPolicy::new("allow-mock-write", ["mcp__mock__write"]))
        .with_mcp_server(mock_spec("mock", &log, None, None));
    let (composition, _publisher) = build_persistent_with_governance(&config, governance)
        .await
        .expect("build persistent composition with governance");
    let pool = open(&config.database_path())
        .await
        .expect("open the same database");
    // The Engine generates its own Session ID during create_session; the Attempt cannot be
    // pre-bound to it. Seed an ordinary Attempt and let the Operation record the actual Session.
    seed_task(
        &pool,
        "task-production",
        "attempt-production",
        "session-placeholder",
    )
    .await;

    let application = composition.application().expect("application").clone();
    let request = TurnRequest::new(
        TaskId::new("task-production"),
        AttemptId::new("attempt-production"),
        "hello",
        SessionOptions {
            track: Track::Chat,
            workdir: dir.path().display().to_string(),
            ..SessionOptions::default()
        },
    )
    .with_snapshot_hash("snapshot-production-wiring");
    let turn = tokio::time::timeout(Duration::from_secs(20), application.run_turn(request))
        .await
        .expect("production turn finishes");
    assert_eq!(
        turn.output.expect("production turn succeeds"),
        "production wiring ok"
    );
    assert_eq!(turn.tool_calls.len(), 1);
    assert!(turn.tool_calls[0].ok, "{:?}", turn.tool_calls[0]);
    let rows = operation_rows(&pool, "task-production").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, "Succeeded");
    assert_eq!(rows[0].tool_name, "mcp__mock__write");
    assert_ne!(rows[0].session_id, "session-placeholder");
    assert!(
        rows[0].session_id.contains("openai-compatible:chat-"),
        "the operation records the real Engine Session ID: {rows:?}"
    );
    let entries = log_entries(&log);
    assert!(
        entries.iter().any(|entry| entry["event"] == "call_started")
            && entries
                .iter()
                .any(|entry| entry["event"] == "call_completed"),
        "production wiring reached the mock MCP server: {entries:?}"
    );
    assert_eq!(provider.requests().len(), 2);
}

#[tokio::test]
async fn a09_pre_cancelled_turn_never_creates_or_starts_a_session() {
    let counters = Arc::new(ProbeCounters::default());
    let factory = Arc::new(TrackingSessionFactory {
        counters: Arc::clone(&counters),
        create_gate: None,
    });
    let orchestrator = Orchestrator::new(factory);
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let request = TurnRequest::new(
        TaskId::new("task-pre-cancel"),
        AttemptId::new("attempt-pre-cancel"),
        "hello",
        SessionOptions::default(),
    )
    .with_cancellation(cancellation);
    let result = run_turn(Arc::new(orchestrator), request).await;
    assert!(matches!(result.output, Err(AgentError::Cancelled)));
    assert_eq!(
        counters.create.load(Ordering::SeqCst),
        0,
        "a pre-cancelled turn must not create a Session"
    );
    assert_eq!(counters.prompt.load(Ordering::SeqCst), 0);
    assert_eq!(counters.close.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a09_cancellation_during_session_creation_never_starts_a_prompt() {
    let counters = Arc::new(ProbeCounters::default());
    let gate = Arc::new(CreateGate {
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let factory = Arc::new(TrackingSessionFactory {
        counters: Arc::clone(&counters),
        create_gate: Some(Arc::clone(&gate)),
    });
    let orchestrator = Arc::new(Orchestrator::new(factory));
    let cancellation = CancellationToken::new();
    let request = TurnRequest::new(
        TaskId::new("task-create-cancel"),
        AttemptId::new("attempt-create-cancel"),
        "hello",
        SessionOptions::default(),
    )
    .with_cancellation(cancellation.clone());
    let running = tokio::spawn(async move { orchestrator.run_turn(request).await });
    gate.started.notified().await;
    cancellation.cancel();
    gate.release.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(10), running)
        .await
        .expect("turn finishes")
        .expect("turn task");
    assert!(matches!(result.output, Err(AgentError::Cancelled)));
    assert_eq!(counters.create.load(Ordering::SeqCst), 1);
    assert_eq!(
        counters.prompt.load(Ordering::SeqCst),
        0,
        "a Session created after cancellation must not enter its prompt"
    );
    assert_eq!(counters.close.load(Ordering::SeqCst), 1);
}

fn source_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                files.push(path);
            }
        }
    }
    files
}

#[test]
fn a13_no_bypass_path_enumerates_tool_execution_call_sites() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let files = source_files(&root);
    let mut executor_impls = Vec::new();
    let mut proxy_constructions = Vec::new();
    let mut governed_constructions = Vec::new();
    for file in &files {
        let content = std::fs::read_to_string(file).expect("read source");
        let relative = file
            .strip_prefix(&root)
            .expect("relative source path")
            .to_string_lossy()
            .replace('\\', "/");
        for line in content.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("impl ToolExecutor for") {
                let name = rest
                    .trim_end_matches('{')
                    .split_whitespace()
                    .next()
                    .unwrap_or_default();
                executor_impls.push((relative.clone(), name.to_string()));
            }
            if trimmed.contains("McpToolProxy::new(") {
                proxy_constructions.push((relative.clone(), trimmed.to_string()));
            }
            if trimmed.contains("LedgerBoundToolExecutor::new(") {
                governed_constructions.push((relative.clone(), trimmed.to_string()));
            }
        }
    }
    assert!(
        executor_impls
            .iter()
            .any(|(_, name)| name == "LedgerBoundToolExecutor"),
        "governed executor must exist: {executor_impls:?}"
    );
    assert!(
        executor_impls
            .iter()
            .any(|(_, name)| name == "McpToolProxy"),
        "MCP proxy must exist: {executor_impls:?}"
    );
    assert!(
        proxy_constructions.len() == 1
            && proxy_constructions[0].0 == "bootstrap/composition_root.rs",
        "the MCP proxy may only be constructed by the composition root: {proxy_constructions:?}"
    );
    assert!(
        governed_constructions
            .iter()
            .all(|(file, _)| file == "bootstrap/composition_root.rs"
                || file == "runtime/tool_ledger.rs"),
        "governed executor may only be constructed by wiring/tests: {governed_constructions:?}"
    );
    let tool_ledger =
        std::fs::read_to_string(root.join("runtime/tool_ledger.rs")).expect("read tool_ledger");
    let decide = tool_ledger
        .find("self.permission.decide(")
        .expect("permission decision call");
    let blast = tool_ledger
        .find("blast_radius_action(")
        .expect("blast_radius registry check");
    let begin = tool_ledger
        .find("begin_tool_operation(start)")
        .expect("Executing commit");
    let upstream = tool_ledger
        .find("self.upstream.execute(&request)")
        .expect("upstream call");
    let finish = tool_ledger[upstream..]
        .find(".finish(")
        .map(|offset| upstream + offset)
        .expect("terminal write after the upstream call");
    assert!(
        decide < blast && blast < begin && begin < upstream && upstream < finish,
        "governed order must be authorization -> blast_radius -> Executing -> upstream -> terminal"
    );
    let proxy = std::fs::read_to_string(root.join("adapters/mcp/proxy.rs")).expect("read proxy");
    assert!(
        proxy.contains("command.env_clear()"),
        "spawned MCP servers must start from a cleared environment"
    );
}

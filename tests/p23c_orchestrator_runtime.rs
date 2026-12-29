// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! P23-C runtime orchestrator tests (Issue #11 C-03, C-05, C-06, C-12).
//!
//! The `sys_*` tools are driven through `ToolExecutor::execute` under a real
//! `ToolExecutionScope`, exactly as the governed executor calls them in production.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use octog::adapters::storage::sqlite::orchestration::{
    ProcessProbe, SqliteAgentInbox, SqliteParentWaitRepository, SqliteProcessStopEvidence,
    SqliteStandingAuthorizationStore, SqliteSubTaskRepository,
};
use octog::adapters::storage::sqlite::{migration_delta_after_second_run, open};
use octog::contracts::agent_spec::{
    AgentSpec, Executor, ExecutorConfig, Guardrails, OsEnv, PolicyDeclaration, SPEC_VERSION, Tools,
};
use octog::contracts::errors::{StorageError, TaskError};
use octog::contracts::models::{AttemptId, OperationId, SessionId, TaskId, TaskStatus, Track};
use octog::contracts::orchestration::{
    AgentResolver, ChildWorktrees, FencedWrite, LaunchCommand, LaunchedWorker, Purpose,
    StandingAuthorization, SubTaskRepository, WorkerLauncher,
};
use octog::contracts::ports::{
    CreateTaskRequest, OperationOutcome, TaskRepository, ToolCallRequest, ToolExecutor,
    WorktreeSnapshot,
};
use octog::kernel::policy_scope::ToolExecutionScope;
use octog::kernel::policy_scope::with_tool_scope;
use octog::runtime::orchestration::{SubTaskOrchestrator, tool_names};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

struct Peers(BTreeMap<String, AgentSpec>);

impl AgentResolver for Peers {
    fn resolve(&self, agent: &str) -> Option<AgentSpec> {
        self.0.get(agent).cloned()
    }
}

fn peer(name: &str, spawn: bool, harness: &str) -> AgentSpec {
    AgentSpec {
        spec_version: SPEC_VERSION,
        name: name.to_string(),
        description: String::new(),
        spawn,
        executor: Executor {
            kind: "acp".to_string(),
            model: None,
            context_window: None,
            config: ExecutorConfig {
                harness: harness.to_string(),
            },
        },
        prompt: String::new(),
        asynchronous: true,
        cancellable: true,
        timers: false,
        os_env: OsEnv {
            cwd: ".".to_string(),
        },
        tools: Tools::default(),
        guardrails: Guardrails {
            ask_timeout: None,
            policies: (BTreeMap::new())
                .into_iter()
                .collect::<BTreeMap<octog::contracts::agent_spec::PolicyName, PolicyDeclaration>>(),
        },
    }
}

#[derive(Default)]
struct WorkerWorktree {
    removed: AtomicBool,
}

#[async_trait::async_trait]
impl ChildWorktrees for WorkerWorktree {
    async fn ensure(&self, _: &TaskId, _: Option<&str>) -> Result<String, StorageError> {
        unreachable!("the worker is already running")
    }

    async fn exists(&self, _: &TaskId) -> Result<bool, StorageError> {
        Ok(!self.removed.load(Ordering::Relaxed))
    }

    async fn remove(&self, child: &TaskId) -> Result<(), StorageError> {
        assert_eq!(child.as_str(), "parent-a");
        assert!(!self.removed.swap(true, Ordering::Relaxed));
        Ok(())
    }

    async fn state_of(&self, _: &TaskId) -> Result<WorktreeSnapshot, StorageError> {
        unreachable!("cancellation does not check drift")
    }
}

struct Harness {
    worktree: Arc<WorkerWorktree>,
    _temp: tempfile::TempDir,
    pool: sqlx::SqlitePool,
    tasks: Arc<SqliteTaskLedger>,
    authorizations: Arc<SqliteStandingAuthorizationStore>,
    orchestrator: Arc<
        SubTaskOrchestrator<
            SqliteSubTaskRepository,
            SqliteAgentInbox,
            SqliteParentWaitRepository,
            SqliteTaskLedger,
        >,
    >,
}

type SqliteTaskLedger = octog::adapters::storage::sqlite::ledger::SqliteTaskLedger;

async fn harness(quota: u32) -> Harness {
    harness_with_probe(quota, Arc::new(|_, _| Box::pin(async { Ok(false) }))).await
}

async fn harness_with_probe(quota: u32, probe: ProcessProbe) -> Harness {
    build_harness(quota, probe, None).await
}

async fn build_harness(
    quota: u32,
    probe: ProcessProbe,
    launcher: Option<Arc<dyn WorkerLauncher>>,
) -> Harness {
    let temp = tempfile::TempDir::new().expect("temp dir");
    let pool = open(&temp.path().join("octog.db")).await.expect("pool");
    migration_delta_after_second_run(&pool)
        .await
        .expect("migrate");
    let tasks = Arc::new(SqliteTaskLedger::new(pool.clone()));
    let agents = Arc::new(Peers(BTreeMap::from([
        ("reviewer".to_string(), peer("reviewer", true, "acp:claude")),
        ("nospawn".to_string(), peer("nospawn", false, "acp:pi")),
    ])));
    let clock: octog::runtime::orchestration::Clock = Arc::new(|| 1_000);
    let worktree = Arc::new(WorkerWorktree::default());
    let orchestrator = Arc::new(
        SubTaskOrchestrator::new(
            Arc::new(SqliteSubTaskRepository::new(pool.clone())),
            Arc::new(SqliteAgentInbox::new(pool.clone())),
            Arc::new(SqliteParentWaitRepository::new(pool.clone())),
            tasks.clone(),
            octog::runtime::orchestration::OrchestrationPorts {
                agents,
                stops: Arc::new(SqliteProcessStopEvidence::new(pool.clone(), probe)),
                auth: Arc::new(SqliteStandingAuthorizationStore::new(pool.clone())),
                // Only the cancellation tests need a pre-existing worktree.
                worktrees: launcher
                    .is_none()
                    .then(|| worktree.clone() as Arc<dyn ChildWorktrees>),
                launcher,
                baselines: None,
            },
            clock,
        )
        .with_quota_limit(quota),
    );
    Harness {
        worktree,
        _temp: temp,
        pool: pool.clone(),
        tasks,
        authorizations: Arc::new(SqliteStandingAuthorizationStore::new(pool.clone())),
        orchestrator,
    }
}

/// Binds the operator grant every test parent runs under: both dispatch tools.
async fn authorize(h: &Harness, task: &str, attempt: &str, purpose: Purpose) {
    use octog::contracts::orchestration::StandingAuthorizationStore;
    h.authorizations
        .bind(StandingAuthorization {
            task_id: TaskId::new(task),
            attempt_id: AttemptId::new(attempt),
            principal: "operator".to_string(),
            harness_id: "acp:claude".to_string(),
            purpose,
            tool_set: r#"["sys_session_send","sys_session_create"]"#.to_string(),
            expires_at_millis: 10_000,
        })
        .await
        .expect("bind grant");
}

async fn seed(h: &Harness, id: &str, status: TaskStatus, attempt: &str) {
    h.tasks
        .create(CreateTaskRequest {
            task_id: TaskId::new(id),
            status,
            created_at_millis: 0,
        })
        .await
        .expect("seed task");
    let session = format!("session-{attempt}");
    sqlx::query("INSERT INTO sessions (id, created_at) VALUES (?, 0)")
        .bind(&session)
        .execute(&h.pool)
        .await
        .expect("session");
    sqlx::query(
        "INSERT INTO attempts (id, task_id, session_id, reason, started_at)
         VALUES (?, ?, ?, 'test', 0)",
    )
    .bind(attempt)
    .bind(id)
    .bind(&session)
    .execute(&h.pool)
    .await
    .expect("attempt");
}

fn scope(task: &str, attempt: &str) -> Arc<ToolExecutionScope> {
    Arc::new(ToolExecutionScope::new(
        TaskId::new(task),
        AttemptId::new(attempt),
        SessionId::new("s"),
        Track::Task,
        ".".to_string(),
        "snap".to_string(),
        None,
        CancellationToken::new(),
    ))
}

async fn call(
    h: &Harness,
    task: &str,
    attempt: &str,
    tool: &str,
    arguments: serde_json::Value,
) -> octog::contracts::ports::ToolCallOutcome {
    let scope = scope(task, attempt);
    with_tool_scope(
        scope,
        h.orchestrator.execute(&ToolCallRequest {
            call_id: "call".to_string(),
            normalized_name: tool.to_string(),
            arguments_json: arguments.to_string(),
        }),
    )
    .await
    .expect("tool outcome")
}

async fn status(h: &Harness, id: &str) -> TaskStatus {
    h.tasks.get(&TaskId::new(id)).await.unwrap().status
}

/// C-03: `sys_session_send` charges the parent Attempt quota; the 7th send is denied with
/// zero side effects and a child is never created for it.
#[tokio::test]
async fn c03_session_send_enforces_the_quota_through_the_tool_path() {
    let h = harness(6).await;
    seed(&h, "parent", TaskStatus::Running, "att").await;
    authorize(&h, "parent", "att", Purpose::Implement).await;
    for index in 1..=6 {
        let outcome = call(
            &h,
            "parent",
            "att",
            tool_names::SESSION_SEND,
            serde_json::json!({ "agent": "reviewer", "title": format!("t{index}"), "message": "go" }),
        )
        .await;
        assert!(
            outcome.ok,
            "send {index} must succeed: {}",
            outcome.output_json
        );
    }
    let seventh = call(
        &h,
        "parent",
        "att",
        tool_names::SESSION_SEND,
        serde_json::json!({ "agent": "reviewer", "title": "t7", "message": "go" }),
    )
    .await;
    assert!(!seventh.ok);
    assert!(
        seventh.output_json.contains("quota exhausted"),
        "the refusal must name the quota, got {}",
        seventh.output_json
    );
    let children: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM subtasks")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(children, 6, "the refused send must create no child");

    // The message handed to `sys_session_send` is persisted on the child and read back
    // through the lineage: a child must never be dispatched without its prompt.
    let lineage = octog::contracts::orchestration::SubTaskRepository::lineage(
        &*orchestrator_subtasks(&h),
        &TaskId::new("parent-t1"),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(lineage.prompt, "go");
}

fn orchestrator_subtasks(
    h: &Harness,
) -> std::sync::Arc<octog::adapters::storage::sqlite::orchestration::SqliteSubTaskRepository> {
    std::sync::Arc::new(
        octog::adapters::storage::sqlite::orchestration::SqliteSubTaskRepository::new(
            h.pool.clone(),
        ),
    )
}

/// Boundary: an undeclared agent is denied before any persistence and consumes no quota.
/// Every declared peer is addressable by `sys_session_send`: `spawn` is a root-only flag
/// about the caller's right to `sys_session_create`, not a property of the peer (RFC §1.1).
#[tokio::test]
async fn unknown_agents_are_denied_and_declared_peers_are_addressable() {
    let h = harness(6).await;
    seed(&h, "parent", TaskStatus::Running, "att").await;
    authorize(&h, "parent", "att", Purpose::Implement).await;
    let ghost = call(
        &h,
        "parent",
        "att",
        tool_names::SESSION_SEND,
        serde_json::json!({ "agent": "ghost", "title": "t", "message": "go" }),
    )
    .await;
    assert!(!ghost.ok, "an undeclared agent must be denied");
    let used: i64 = sqlx::query_scalar("SELECT COALESCE(SUM(used), 0) FROM dispatch_quota")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(used, 0, "a denied send must not consume quota");

    // The test resolver sets `spawn: false` on this peer, as a real peer always is.
    let peer = call(
        &h,
        "parent",
        "att",
        tool_names::SESSION_SEND,
        serde_json::json!({ "agent": "nospawn", "title": "t", "message": "go" }),
    )
    .await;
    assert!(
        peer.ok,
        "a declared peer is addressable regardless of the root-only spawn flag"
    );

    // `sys_session_create` is gated by the root agent's `spawn`, which the test resolver
    // leaves at the default (`false`): refused before any child is created.
    let create = call(
        &h,
        "parent",
        "att",
        tool_names::SESSION_CREATE,
        serde_json::json!({ "agent": "reviewer", "title": "c", "message": "go" }),
    )
    .await;
    assert!(
        !create.ok,
        "sys_session_create requires the root agent to declare spawn: true"
    );
    let children: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM subtasks WHERE title = 'c'")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(children, 0);
}
/// C-05: a child failure wakes the parked parent; a second outcome of the same batch is
/// deduplicated by the inbox key and produces no second wake.
#[tokio::test]
async fn c05_child_failure_wakes_the_parked_parent_once() {
    let h = harness(6).await;
    seed(&h, "parent", TaskStatus::Running, "att").await;
    authorize(&h, "parent", "att", Purpose::Implement).await;
    call(
        &h,
        "parent",
        "att",
        tool_names::SESSION_SEND,
        serde_json::json!({ "agent": "reviewer", "title": "one", "message": "go" }),
    )
    .await;
    let child = "parent-one";
    assert!(
        h.orchestrator
            .park_parent(&identity("parent", "att"))
            .await
            .unwrap()
    );
    assert_eq!(status(&h, "parent").await, TaskStatus::WaitingChildren);

    sqlx::query("UPDATE tasks SET status = 'failed' WHERE id = ?")
        .bind(child)
        .execute(&h.pool)
        .await
        .unwrap();
    assert!(
        h.orchestrator
            .on_child_terminal(&TaskId::new(child), TaskStatus::Failed)
            .await
            .unwrap()
    );
    assert_eq!(status(&h, "parent").await, TaskStatus::Queued);
    // Redelivery of the same completion: one inbox effect, no second wake.
    assert!(
        !h.orchestrator
            .on_child_terminal(&TaskId::new(child), TaskStatus::Failed)
            .await
            .unwrap()
    );
    assert_eq!(status(&h, "parent").await, TaskStatus::Queued);
    let entries: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_inbox")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(entries, 1);
}

/// C-05: a partial completion keeps the parent parked (inbox only); the last completion wakes.
#[tokio::test]
async fn c05_partial_completion_stays_parked_and_the_last_one_wakes() {
    let h = harness(6).await;
    seed(&h, "parent", TaskStatus::Running, "att").await;
    authorize(&h, "parent", "att", Purpose::Implement).await;
    for title in ["a", "b"] {
        call(
            &h,
            "parent",
            "att",
            tool_names::SESSION_SEND,
            serde_json::json!({ "agent": "reviewer", "title": title, "message": "go" }),
        )
        .await;
    }
    h.orchestrator
        .park_parent(&identity("parent", "att"))
        .await
        .unwrap();
    sqlx::query("UPDATE tasks SET status = 'completed' WHERE id = 'parent-a'")
        .execute(&h.pool)
        .await
        .unwrap();
    assert!(
        !h.orchestrator
            .on_child_terminal(&TaskId::new("parent-a"), TaskStatus::Completed)
            .await
            .unwrap()
    );
    assert_eq!(status(&h, "parent").await, TaskStatus::WaitingChildren);
    sqlx::query("UPDATE tasks SET status = 'completed' WHERE id = 'parent-b'")
        .execute(&h.pool)
        .await
        .unwrap();
    assert!(
        h.orchestrator
            .on_child_terminal(&TaskId::new("parent-b"), TaskStatus::Completed)
            .await
            .unwrap()
    );
    assert_eq!(status(&h, "parent").await, TaskStatus::Queued);
}

/// C-05: a child `NeedsHumanCheck` is not terminal: inbox only, no wake.
#[tokio::test]
async fn c05_child_needs_human_check_does_not_wake_the_parent() {
    let h = harness(6).await;
    seed(&h, "parent", TaskStatus::Running, "att").await;
    authorize(&h, "parent", "att", Purpose::Implement).await;
    call(
        &h,
        "parent",
        "att",
        tool_names::SESSION_SEND,
        serde_json::json!({ "agent": "reviewer", "title": "one", "message": "go" }),
    )
    .await;
    h.orchestrator
        .park_parent(&identity("parent", "att"))
        .await
        .unwrap();
    assert!(
        !h.orchestrator
            .on_child_terminal(&TaskId::new("parent-one"), TaskStatus::NeedsHumanCheck)
            .await
            .unwrap()
    );
    assert_eq!(status(&h, "parent").await, TaskStatus::WaitingChildren);
}

/// C-12: `sys_read_inbox` returns the unread entries once and consumes them; a second read
/// is empty and no entry is re-enqueued.
#[tokio::test]
async fn c12_read_inbox_consumes_entries_once() {
    let h = harness(6).await;
    seed(&h, "parent", TaskStatus::Running, "att").await;
    authorize(&h, "parent", "att", Purpose::Implement).await;
    call(
        &h,
        "parent",
        "att",
        tool_names::SESSION_SEND,
        serde_json::json!({ "agent": "reviewer", "title": "one", "message": "go" }),
    )
    .await;
    sqlx::query("UPDATE tasks SET status = 'completed' WHERE id = 'parent-one'")
        .execute(&h.pool)
        .await
        .unwrap();
    h.orchestrator
        .on_child_terminal(&TaskId::new("parent-one"), TaskStatus::Completed)
        .await
        .unwrap();
    let first = call(
        &h,
        "parent",
        "att",
        tool_names::READ_INBOX,
        serde_json::json!({}),
    )
    .await;
    assert!(first.ok);
    let parsed: serde_json::Value = serde_json::from_str(&first.output_json).unwrap();
    assert_eq!(parsed.as_array().unwrap().len(), 1);
    assert_eq!(parsed[0]["kind"], "completed");
    let second = call(
        &h,
        "parent",
        "att",
        tool_names::READ_INBOX,
        serde_json::json!({}),
    )
    .await;
    assert!(second.ok);
    assert_eq!(second.output_json, "[]");
    // Re-delivering the same completion after consumption does not re-enqueue it.
    h.orchestrator
        .on_child_terminal(&TaskId::new("parent-one"), TaskStatus::Completed)
        .await
        .unwrap();
    let third = call(
        &h,
        "parent",
        "att",
        tool_names::READ_INBOX,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(third.output_json, "[]");
}

/// C-06: a call without a tool scope fails closed; the quota is untouched.
#[tokio::test]
async fn calls_without_a_durable_scope_fail_closed() {
    let h = harness(6).await;
    seed(&h, "parent", TaskStatus::Running, "att").await;
    authorize(&h, "parent", "att", Purpose::Implement).await;
    let refused = h
        .orchestrator
        .execute(&ToolCallRequest {
            call_id: "c".to_string(),
            normalized_name: tool_names::SESSION_SEND.to_string(),
            arguments_json: r#"{"agent":"reviewer","title":"t","message":"go"}"#.to_string(),
        })
        .await;
    assert!(refused.is_err(), "no scope must mean no execution");
}

fn identity(task: &str, attempt: &str) -> octog::runtime::orchestration::ToolExecutionIdentity {
    octog::runtime::orchestration::ToolExecutionIdentity {
        task_id: TaskId::new(task),
        attempt_id: AttemptId::new(attempt),
        root_task_id: TaskId::new(task),
        snapshot_hash: "snap".to_string(),
    }
}

/// C-05: with no non-terminal children, `park_parent` does not park.
#[tokio::test]
async fn park_parent_without_pending_children_is_a_no_op() {
    let h = harness(6).await;
    seed(&h, "parent", TaskStatus::Running, "att").await;
    authorize(&h, "parent", "att", Purpose::Implement).await;
    assert!(
        !h.orchestrator
            .park_parent(&identity("parent", "att"))
            .await
            .unwrap()
    );
    assert_eq!(status(&h, "parent").await, TaskStatus::Running);
}

async fn seed_siblings(h: &Harness) {
    seed(h, "parent", TaskStatus::Running, "first").await;
    authorize(h, "parent", "first", Purpose::Implement).await;
    for title in ["a", "b"] {
        assert!(
            call(
                h,
                "parent",
                "first",
                tool_names::SESSION_SEND,
                serde_json::json!({"agent":"reviewer","title":title,"message":"go"})
            )
            .await
            .ok
        );
    }
}

#[tokio::test]
async fn regression_remaining_child_wakes_the_current_parent_attempt() {
    let h = harness(6).await;
    seed_siblings(&h).await;
    let parent = TaskId::new("parent");
    let a = TaskId::new("parent-a");
    let b = TaskId::new("parent-b");
    assert!(
        h.orchestrator
            .park_parent(&identity("parent", "first"))
            .await
            .unwrap()
    );
    sqlx::query("UPDATE tasks SET status='failed' WHERE id='parent-a'")
        .execute(&h.pool)
        .await
        .unwrap();
    assert!(
        h.orchestrator
            .on_child_terminal(&a, TaskStatus::Failed)
            .await
            .unwrap()
    );
    assert_eq!(status(&h, "parent").await, TaskStatus::Queued);

    // The scheduler starts another turn while B is still outstanding from the first.
    sqlx::query("UPDATE attempts SET ended_at=1000 WHERE id='first'")
        .execute(&h.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO sessions (id,created_at) VALUES ('s2',1000)")
        .execute(&h.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO attempts (id,task_id,session_id,reason,started_at)
         VALUES ('second','parent','s2','wake',1000)",
    )
    .execute(&h.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE tasks SET status='running' WHERE id='parent'")
        .execute(&h.pool)
        .await
        .unwrap();
    assert!(
        h.orchestrator
            .park_parent(&identity("parent", "second"))
            .await
            .unwrap()
    );
    assert!(
        !h.orchestrator
            .on_child_terminal(&a, TaskStatus::Failed)
            .await
            .unwrap()
    );
    assert_eq!(status(&h, "parent").await, TaskStatus::WaitingChildren);

    sqlx::query("UPDATE tasks SET status='completed' WHERE id='parent-b'")
        .execute(&h.pool)
        .await
        .unwrap();
    // A failed wake must leave the notification retryable.
    sqlx::query(
        "CREATE TRIGGER reject_wake BEFORE INSERT ON outbox
         WHEN NEW.event_id LIKE 'parent-woken-%'
         BEGIN SELECT RAISE(ABORT, 'simulate outbox failure'); END",
    )
    .execute(&h.pool)
    .await
    .unwrap();
    assert!(
        h.orchestrator
            .on_child_terminal(&b, TaskStatus::Completed)
            .await
            .is_err()
    );
    assert_eq!(status(&h, "parent").await, TaskStatus::WaitingChildren);
    sqlx::query("DROP TRIGGER reject_wake")
        .execute(&h.pool)
        .await
        .unwrap();
    assert!(
        h.orchestrator
            .on_child_terminal(&b, TaskStatus::Completed)
            .await
            .unwrap()
    );
    assert!(
        !h.orchestrator
            .on_child_terminal(&b, TaskStatus::Completed)
            .await
            .unwrap()
    );
    assert_eq!(
        h.tasks.get(&parent).await.unwrap().status,
        TaskStatus::Queued
    );
    let wakes: Vec<String> = sqlx::query_scalar(
        "SELECT parent_attempt_id FROM parent_wakes
         WHERE parent_task_id='parent' ORDER BY parent_attempt_id",
    )
    .fetch_all(&h.pool)
    .await
    .unwrap();
    assert_eq!(wakes, ["first", "second"]);
}

// Advance only while the probe is in flight, after all concurrent SQLite writes.
async fn exhaust_stop_budget() {
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(6)).await;
    tokio::time::resume();
}

async fn running_parent_with_worker(stays_alive: bool) -> (Harness, Arc<Notify>, Arc<Notify>) {
    let probing = Arc::new(Notify::new());
    let stopped = Arc::new(Notify::new());
    let probe: ProcessProbe = {
        let probing = probing.clone();
        let stopped = stopped.clone();
        Arc::new(move |pid, _| {
            assert_eq!(pid, 42);
            probing.notify_one();
            let stopped = stopped.clone();
            Box::pin(async move {
                stopped.notified().await;
                if stays_alive {
                    exhaust_stop_budget().await;
                }
                Ok(stays_alive)
            })
        })
    };
    let h = harness_with_probe(6, probe).await;
    seed_siblings(&h).await;
    reserve_worker(&h, 1, 42, 1001).await;
    (h, probing, stopped)
}

async fn reserve_worker(h: &Harness, expected_fence: u64, pid: u32, now: u64) -> OperationId {
    use octog::contracts::orchestration::{DispatchRequest, ProcessEvidence};

    let repo = SqliteSubTaskRepository::new(h.pool.clone());
    let reservation = repo
        .reserve_dispatch(DispatchRequest {
            parent_task_id: TaskId::new("parent"),
            parent_attempt_id: AttemptId::new("first"),
            child_task_id: TaskId::new("parent-a"),
            session_id: "session-a".into(),
            engine_id: "acp:claude".into(),
            quota_limit: 6,
            timestamp_millis: now,
        })
        .await
        .unwrap();
    let token = reservation.dispatch.fencing_token;
    assert_eq!(token, expected_fence);
    let operation = reservation.dispatch.operation_id;
    let recorded = repo
        .record_worker_evidence(
            &operation,
            token,
            ProcessEvidence {
                operation_id: operation.clone(),
                pid,
                process_start: if pid == 42 { "start-a" } else { "start-b" }.into(),
                tree_snapshot: "[]".into(),
                recorded_at_millis: now + 1,
            },
        )
        .await
        .unwrap();
    assert_eq!(recorded, FencedWrite::Committed);
    operation
}

// Keep checking the original dispatch even after the replacement has been reserved.
async fn initial_operation(h: &Harness) -> OperationId {
    let id: String = sqlx::query_scalar(
        "SELECT operation_id FROM dispatches WHERE child_task_id='parent-a' ORDER BY seq LIMIT 1",
    )
    .fetch_one(&h.pool)
    .await
    .unwrap();
    OperationId::new(id)
}

async fn parked_parent_with_worker(stays_alive: bool) -> (Harness, Arc<Notify>, Arc<Notify>) {
    let (h, probing, stopped) = running_parent_with_worker(stays_alive).await;
    assert!(
        h.orchestrator
            .park_parent(&identity("parent", "first"))
            .await
            .unwrap()
    );

    (h, probing, stopped)
}

#[tokio::test]
async fn review_parent_cancel_finishes_after_a_sibling_wakes_it_during_stop() {
    let (h, probing, stopped) = parked_parent_with_worker(false).await;
    let parent = TaskId::new("parent");
    let manager = h.orchestrator.task_manager();
    let wake = async {
        probing.notified().await;
        assert_eq!(status(&h, "parent-a").await, TaskStatus::Running);
        sqlx::query("UPDATE tasks SET status='failed' WHERE id='parent-b'")
            .execute(&h.pool)
            .await
            .unwrap();
        assert!(
            h.orchestrator
                .on_child_terminal(&TaskId::new("parent-b"), TaskStatus::Failed)
                .await
                .unwrap()
        );
        assert_eq!(status(&h, "parent").await, TaskStatus::Queued);
        stopped.notify_one();
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(manager.cancel(&parent, 1010), wake)
    })
    .await
    .expect("cancellation must reach and finish the stop check");
    let task = result.expect("a concurrent wake must not strand a partially cancelled tree");
    assert_eq!(task.status, TaskStatus::Cancelled);
    assert_eq!(h.tasks.get(&parent).await.unwrap(), task);
    assert_eq!(status(&h, "parent-a").await, TaskStatus::Cancelled);
    assert_eq!(status(&h, "parent-b").await, TaskStatus::Failed);
    let events = h.tasks.events(&parent).await.unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "task.cancelled")
            .count(),
        1
    );
}

async fn assert_no_child_cancellation(h: &Harness) {
    assert_eq!(status(h, "parent-a").await, TaskStatus::Running);
    assert_eq!(status(h, "parent").await, TaskStatus::WaitingChildren);
    assert_no_cancellation_effects(h).await;
}

async fn assert_no_cancellation_effects(h: &Harness) {
    assert!(!h.worktree.removed.load(Ordering::Relaxed));
    let effects: (i64, i64, i64) = sqlx::query_as(
        "SELECT
            (SELECT COUNT(*) FROM task_events WHERE task_id='parent-a'
             AND kind IN ('task.cancelled', 'cancel_confirmed', 'cancel_unconfirmed')),
            (SELECT COUNT(*) FROM outbox WHERE event_id IN
             ('task-cancelled-parent-a', 'cancel-confirmed-parent-a')
             OR event_id LIKE 'cancel-unconfirmed-parent-a-%'),
            (SELECT COUNT(*) FROM agent_inbox WHERE child_task_id='parent-a')",
    )
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(effects, (0, 0, 0));
}

async fn dispatch_state(h: &Harness) -> (String, bool, i64) {
    sqlx::query_as(
        "SELECT o.status, a.ended_at IS NOT NULL,
            (SELECT COUNT(*) FROM task_events WHERE task_id='parent' AND kind='dispatch_finished')
         FROM operations o JOIN attempts a ON a.id='attempt-' || o.id WHERE o.id=?",
    )
    .bind(initial_operation(h).await.as_str())
    .fetch_one(&h.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn rejected_dispatch_after_fence_change_preserves_child_and_allows_retry() {
    let (h, probing, stopped) = parked_parent_with_worker(false).await;
    let child = TaskId::new("parent-a");
    let manager = h.orchestrator.task_manager();
    let rebind = async {
        probing.notified().await;
        sqlx::query("UPDATE dispatches SET fencing_token = 2 WHERE operation_id = ?")
            .bind(initial_operation(&h).await.as_str())
            .execute(&h.pool)
            .await
            .unwrap();
        stopped.notify_one();
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(manager.cancel(&child, 1010), rebind)
    })
    .await
    .expect("cancellation must reach and finish the stop check");
    assert!(
        matches!(
            result,
            Err(TaskError::Storage(StorageError::Conflict { .. }))
        ),
        "{result:?}"
    );
    assert_no_child_cancellation(&h).await;
    assert_eq!(dispatch_state(&h).await, ("Executing".into(), false, 0));

    stopped.notify_one();
    let retry = manager.cancel(&child, 1011).await.unwrap();
    assert_eq!(retry.status, TaskStatus::Cancelled);
    assert_eq!(dispatch_state(&h).await, ("Cancelled".into(), true, 1));
    assert!(h.worktree.removed.load(Ordering::Relaxed));
    assert_eq!(status(&h, "parent").await, TaskStatus::Queued);
}

#[tokio::test]
async fn rejected_dispatch_after_completion_does_not_report_tool_success() {
    use octog::runtime::orchestration::{TaskAddress, ToolRefusal};

    let (h, probing, stopped) = parked_parent_with_worker(false).await;
    let parent = identity("parent", "first");
    let address = TaskAddress {
        task_id: "parent-a".into(),
    };
    let finish = async {
        probing.notified().await;
        let repo = SqliteSubTaskRepository::new(h.pool.clone());
        let write = repo
            .complete_dispatch(
                &initial_operation(&h).await,
                1,
                OperationOutcome::Succeeded,
                1009,
            )
            .await
            .unwrap();
        assert_eq!(write, FencedWrite::Committed);
        stopped.notify_one();
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(h.orchestrator.cancel_task(&parent, address), finish)
    })
    .await
    .expect("cancellation must reach and finish the stop check");
    assert!(
        matches!(
            result,
            Err(ToolRefusal::Storage(StorageError::Conflict { .. }))
        ),
        "{result:?}"
    );
    assert_no_child_cancellation(&h).await;
    assert_eq!(dispatch_state(&h).await, ("Succeeded".into(), true, 1));
}

async fn assert_cancel_rolls_back(trigger: &'static str) {
    let (h, _, stopped) = parked_parent_with_worker(false).await;
    sqlx::query(trigger).execute(&h.pool).await.unwrap();
    stopped.notify_one();
    let manager = h.orchestrator.task_manager();
    let result = manager.cancel(&TaskId::new("parent"), 1010).await;
    assert!(
        matches!(
            result,
            Err(TaskError::Storage(StorageError::Unavailable { .. }))
        ),
        "{result:?}"
    );
    assert_no_child_cancellation(&h).await;
    assert_eq!(dispatch_state(&h).await, ("Executing".into(), false, 0));
}

#[tokio::test]
async fn rejected_dispatch_event_rolls_back_the_entire_cancellation() {
    assert_cancel_rolls_back(
        "CREATE TRIGGER reject_finish BEFORE INSERT ON task_events
         WHEN NEW.kind = 'dispatch_finished'
         BEGIN SELECT RAISE(ABORT, 'simulate event failure'); END",
    )
    .await;
}

#[tokio::test]
async fn rejected_child_outbox_rolls_back_dispatch_completion() {
    assert_cancel_rolls_back(
        "CREATE TRIGGER reject_cancel BEFORE INSERT ON outbox
         WHEN NEW.event_id = 'cancel-confirmed-parent-a'
         BEGIN SELECT RAISE(ABORT, 'simulate outbox failure'); END",
    )
    .await;
}

#[tokio::test]
async fn rejected_dispatch_cannot_cancel_a_different_child() {
    use octog::contracts::orchestration::ProcessStopEvidence;
    use octog::contracts::ports::TaskTransition;

    let (h, _, _) = parked_parent_with_worker(false).await;
    let transition = TaskTransition {
        task_id: TaskId::new("parent-b"),
        from: TaskStatus::Queued,
        to: TaskStatus::Cancelled,
        event_kind: "cancel_confirmed".into(),
        event_payload: "{}".into(),
        outbox_event_id: "cancel-confirmed-parent-b".into(),
        outbox_topic: "task.orchestration".into(),
        timestamp_millis: 1010,
    };
    let child = TaskId::new("parent-a");
    let dispatch = SqliteSubTaskRepository::new(h.pool.clone())
        .latest_dispatch(&child)
        .await
        .unwrap()
        .unwrap();
    let worker = SqliteProcessStopEvidence::new(
        h.pool.clone(),
        Arc::new(|_, _| Box::pin(async { Ok(false) })),
    )
    .evidence(&child)
    .await
    .unwrap()
    .unwrap();
    let result = h
        .tasks
        .commit_cancellation(
            transition,
            Some(octog::contracts::ports::CancellationDispatch {
                operation_id: dispatch.operation_id,
                fencing_token: dispatch.fencing_token,
                worker: Some(worker),
            }),
        )
        .await;
    assert!(
        matches!(result, Err(StorageError::Conflict { .. })),
        "{result:?}"
    );
    assert_eq!(status(&h, "parent-b").await, TaskStatus::Queued);
    assert_eq!(dispatch_state(&h).await, ("Executing".into(), false, 0));
}

#[tokio::test]
async fn cancel_after_manual_closure_preserves_the_unknown_operation() {
    use octog::adapters::storage::sqlite::ledger::SqliteStartupReconciliation;
    use octog::adapters::storage::sqlite::operation_reviews::SqliteOperationReviewRepository;
    use octog::contracts::models::{
        OperationReviewEvidenceType, OperationReviewId, OperationReviewOutcome,
    };
    use octog::contracts::ports::{OperationReviewRepository, OperationReviewRequest};

    let (h, _, stopped) = parked_parent_with_worker(false).await;
    let child = TaskId::new("parent-a");
    SqliteStartupReconciliation::new(h.pool.clone())
        .startup_reconciliation_at(1010)
        .await
        .unwrap();
    let manager = h.orchestrator.task_manager();
    assert_eq!(status(&h, "parent-a").await, TaskStatus::NeedsHumanCheck);
    assert_eq!(dispatch_state(&h).await, ("Unknown".into(), false, 0));
    assert!(!h.worktree.removed.load(Ordering::Relaxed));

    SqliteOperationReviewRepository::new(h.pool.clone())
        .submit(OperationReviewRequest {
            review_id: OperationReviewId::new("review-a"),
            operation_id: initial_operation(&h).await,
            task_id: TaskId::new("parent"),
            reviewer: "operator".into(),
            reviewed_at_millis: 1012,
            outcome: OperationReviewOutcome::ManuallyClosed,
            evidence_type: OperationReviewEvidenceType::HumanVoucher,
            evidence_ref: "voucher:dispatch-a".into(),
        })
        .await
        .unwrap();

    stopped.notify_one();
    let result = manager.cancel(&child, 1013).await.unwrap();
    assert_eq!(result.status, TaskStatus::Cancelled);
    assert_eq!(status(&h, "parent").await, TaskStatus::Cancelled);
    assert_eq!(dispatch_state(&h).await, ("Unknown".into(), true, 0));
    let review: String = sqlx::query_scalar("SELECT review_status FROM operations WHERE id=?")
        .bind(initial_operation(&h).await.as_str())
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(review, "ManuallyClosed");
    assert!(h.worktree.removed.load(Ordering::Relaxed));
}

#[tokio::test]
async fn cancel_after_completion_cannot_close_a_newer_dispatch() {
    assert_replaced_dispatch_is_untouched(false).await;
}

#[tokio::test]
async fn cancel_timeout_cannot_suspend_a_newer_dispatch() {
    assert_replaced_dispatch_is_untouched(true).await;
}

async fn requeue_worker(h: &Harness) {
    requeue_worker_at(h, 1011).await;
}

async fn requeue_worker_at(h: &Harness, now: u64) {
    use octog::contracts::ports::TaskTransition;

    let child = TaskId::new("parent-a");
    let mut from = status(h, "parent-a").await;
    for to in [TaskStatus::NeedsHumanCheck, TaskStatus::Queued] {
        if from == to {
            continue;
        }
        h.tasks
            .commit_transition(TaskTransition {
                task_id: child.clone(),
                from,
                to,
                event_kind: "test_transition".into(),
                event_payload: "{}".into(),
                outbox_event_id: format!("test-transition-{to}"),
                outbox_topic: "task.lifecycle".into(),
                timestamp_millis: now,
            })
            .await
            .unwrap();
        from = to;
    }
}

struct TestLauncher;

#[async_trait::async_trait]
impl WorkerLauncher for TestLauncher {
    fn command_of(&self, harness_id: &str) -> Option<LaunchCommand> {
        Some(LaunchCommand {
            executable: harness_id.to_owned(),
            arguments: vec![],
            env_allowlist: vec![],
            vendor: None,
        })
    }

    async fn launch(&self, _: &LaunchCommand, _: &str) -> Result<LaunchedWorker, StorageError> {
        Ok(LaunchedWorker {
            pid: 42,
            process_start: "start-a".into(),
        })
    }

    async fn terminate(&self, _: &LaunchedWorker) -> Result<(), StorageError> {
        unreachable!("the test completes the dispatch through the repository")
    }
}

async fn launch_harness() -> Harness {
    let h = build_harness(
        6,
        Arc::new(|_, _| Box::pin(async { Ok(false) })),
        Some(Arc::new(TestLauncher)),
    )
    .await;
    seed_siblings(&h).await;
    h
}

#[tokio::test]
async fn same_millisecond_redispatch_issues_a_fresh_fence_and_operation() {
    use octog::contracts::orchestration::ProcessEvidence;

    // The injected clock stays at 1000 throughout both launches.
    let h = launch_harness().await;
    let child = TaskId::new("parent-a");
    let repo = SqliteSubTaskRepository::new(h.pool.clone());
    h.orchestrator.spawn_worker(&child, None).await.unwrap();
    let first = repo.latest_dispatch(&child).await.unwrap().unwrap();
    assert_eq!(
        repo.complete_dispatch(
            &first.operation_id,
            first.fencing_token,
            OperationOutcome::Succeeded,
            1000
        )
        .await
        .unwrap(),
        FencedWrite::Committed
    );
    requeue_worker_at(&h, 1000).await;
    h.orchestrator.spawn_worker(&child, None).await.unwrap();
    let second = repo.latest_dispatch(&child).await.unwrap().unwrap();
    assert_ne!(first.operation_id, second.operation_id);
    assert_eq!(second.fencing_token, first.fencing_token + 1);
    // Even a later observation cannot overwrite the new worker with an old fence.
    let stale = ProcessEvidence {
        operation_id: second.operation_id.clone(),
        pid: 99,
        process_start: "stale".into(),
        tree_snapshot: "[]".into(),
        recorded_at_millis: 1001,
    };
    assert_eq!(
        repo.record_worker_evidence(&second.operation_id, first.fencing_token, stale)
            .await
            .unwrap(),
        FencedWrite::Rejected
    );
    let evidence: String = sqlx::query_scalar(
        "SELECT operation_id FROM child_processes WHERE child_task_id = 'parent-a'",
    )
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(evidence, second.operation_id.as_str());
    assert_eq!(
        repo.complete_dispatch(
            &second.operation_id,
            first.fencing_token,
            OperationOutcome::Failed,
            1000
        )
        .await
        .unwrap(),
        FencedWrite::Rejected
    );
    assert_eq!(
        repo.complete_dispatch(
            &second.operation_id,
            second.fencing_token,
            OperationOutcome::Succeeded,
            1000
        )
        .await
        .unwrap(),
        FencedWrite::Committed
    );
}

#[tokio::test]
async fn redispatch_advances_a_legacy_fence_even_if_the_clock_moves_backwards() {
    let (h, _, _) = running_parent_with_worker(false).await;
    let repo = SqliteSubTaskRepository::new(h.pool.clone());
    let first = initial_operation(&h).await;
    assert_eq!(
        repo.complete_dispatch(&first, 1, OperationOutcome::Succeeded, 1010)
            .await
            .unwrap(),
        FencedWrite::Committed
    );
    requeue_worker(&h).await;
    // Historical dispatches used the worker's wall clock as their fence.
    sqlx::query("UPDATE dispatches SET fencing_token = 1700000000000 WHERE operation_id = ?")
        .bind(first.as_str())
        .execute(&h.pool)
        .await
        .unwrap();
    let second = reserve_worker(&h, 1_700_000_000_001, 43, 900).await;
    assert_eq!(
        repo.complete_dispatch(&second, 1_700_000_000_000, OperationOutcome::Failed, 901)
            .await
            .unwrap(),
        FencedWrite::Rejected
    );
}

#[tokio::test]
async fn exhausted_dispatch_fence_keeps_the_child_queued_without_a_new_attempt() {
    use octog::runtime::orchestration::ToolRefusal;

    let h = launch_harness().await;
    let child = TaskId::new("parent-a");
    let repo = SqliteSubTaskRepository::new(h.pool.clone());
    let first = reserve_worker(&h, 1, 42, 1000).await;
    assert_eq!(
        repo.complete_dispatch(&first, 1, OperationOutcome::Succeeded, 1000)
            .await
            .unwrap(),
        FencedWrite::Committed
    );
    requeue_worker_at(&h, 1000).await;
    sqlx::query("UPDATE dispatches SET fencing_token = ? WHERE operation_id = ?")
        .bind(i64::MAX)
        .bind(first.as_str())
        .execute(&h.pool)
        .await
        .unwrap();
    let result = h.orchestrator.spawn_worker(&child, None).await;
    assert!(
        matches!(
            result,
            Err(ToolRefusal::Storage(
                StorageError::PreconditionFailed { .. }
            ))
        ),
        "{result:?}"
    );
    assert_eq!(status(&h, "parent-a").await, TaskStatus::Queued);
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM attempts WHERE task_id='parent-a'),
                (SELECT COUNT(*) FROM dispatches WHERE child_task_id='parent-a')",
    )
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(counts, (1, 1));
}

#[tokio::test]
async fn cancel_timeout_after_redispatch_has_its_own_notice() {
    let probe: ProcessProbe = Arc::new(|_, _| {
        Box::pin(async {
            exhaust_stop_budget().await;
            Ok(true)
        })
    });
    let h = harness_with_probe(6, probe).await;
    seed_siblings(&h).await;
    let child = TaskId::new("parent-a");
    let manager = h.orchestrator.task_manager();
    reserve_worker(&h, 1, 42, 1001).await;
    assert_eq!(
        manager.cancel(&child, 1010).await.unwrap().status,
        TaskStatus::NeedsHumanCheck
    );
    // The old worker subsequently finishes. A human resumes the child.
    assert_eq!(
        SqliteSubTaskRepository::new(h.pool.clone())
            .complete_dispatch(
                &initial_operation(&h).await,
                1,
                OperationOutcome::Failed,
                1011
            )
            .await
            .unwrap(),
        FencedWrite::Committed
    );
    requeue_worker(&h).await;
    reserve_worker(&h, 2, 43, 1012).await;
    assert_eq!(
        manager.cancel(&child, 1014).await.unwrap().status,
        TaskStatus::NeedsHumanCheck
    );
    let effects: (i64, i64) = sqlx::query_as(
        "SELECT
          (SELECT COUNT(*) FROM task_events WHERE task_id='parent-a' AND kind='cancel_unconfirmed'),
          (SELECT COUNT(*) FROM outbox WHERE event_id LIKE 'cancel-unconfirmed-parent-a-%')",
    )
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(effects, (2, 2));
    assert!(!h.worktree.removed.load(Ordering::Relaxed));
}

async fn assert_replaced_dispatch_is_untouched(stays_alive: bool) {
    let (h, probing, stopped) = running_parent_with_worker(stays_alive).await;
    let repo = SqliteSubTaskRepository::new(h.pool.clone());
    assert_eq!(
        repo.complete_dispatch(
            &initial_operation(&h).await,
            1,
            OperationOutcome::Succeeded,
            1009
        )
        .await
        .unwrap(),
        FencedWrite::Committed
    );
    let manager = h.orchestrator.task_manager();
    let child = TaskId::new("parent-a");
    let replace = async {
        probing.notified().await;
        requeue_worker(&h).await;
        reserve_worker(&h, 2, 43, 1012).await;
        stopped.notify_one();
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(manager.cancel(&child, 1010), replace)
    })
    .await
    .expect("stop check timed out");
    assert!(
        matches!(
            result,
            Err(TaskError::Storage(StorageError::Conflict { .. }))
        ),
        "{result:?}"
    );
    assert_eq!(status(&h, "parent-a").await, TaskStatus::Running);
    assert_eq!(dispatch_state(&h).await, ("Succeeded".into(), true, 1));
    let open: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM operations o JOIN attempts a ON a.id='attempt-' || o.id
         JOIN dispatches d ON o.id=d.operation_id WHERE d.child_task_id='parent-a' AND d.fencing_token=2 AND o.status='Executing' AND a.ended_at IS NULL)",
    )
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert!(open);
    assert_no_cancellation_effects(&h).await;
}

#[tokio::test]
async fn cancel_rejects_a_process_tree_refreshed_during_the_stop_check() {
    assert_refreshed_tree_is_untouched(false).await;
}

#[tokio::test]
async fn cancel_timeout_cannot_suspend_a_worker_with_a_refreshed_process_tree() {
    assert_refreshed_tree_is_untouched(true).await;
}

async fn assert_refreshed_tree_is_untouched(stays_alive: bool) {
    use octog::contracts::orchestration::ProcessEvidence;

    let (h, probing, stopped) = parked_parent_with_worker(stays_alive).await;
    let child = TaskId::new("parent-a");
    let manager = h.orchestrator.task_manager();
    let refresh = async {
        probing.notified().await;
        let op = initial_operation(&h).await;
        let update = SqliteSubTaskRepository::new(h.pool.clone())
            .record_worker_evidence(
                &op,
                1,
                ProcessEvidence {
                    operation_id: op.clone(),
                    pid: 42,
                    process_start: "start-a".into(),
                    tree_snapshot: r#"[[43,"descendant"]]"#.into(),
                    recorded_at_millis: 1011,
                },
            )
            .await
            .unwrap();
        assert_eq!(update, FencedWrite::Committed);
        stopped.notify_one();
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(manager.cancel(&child, 1010), refresh)
    })
    .await
    .expect("stop check timed out");
    assert!(
        matches!(
            result,
            Err(TaskError::Storage(StorageError::Conflict { .. }))
        ),
        "{result:?}"
    );
    assert_no_child_cancellation(&h).await;
    assert_eq!(dispatch_state(&h).await, ("Executing".into(), false, 0));
}

#[tokio::test]
async fn cancel_after_completion_cannot_use_old_evidence_for_another_open_attempt() {
    let (h, _, stopped) = parked_parent_with_worker(false).await;
    let repo = SqliteSubTaskRepository::new(h.pool.clone());
    assert_eq!(
        repo.complete_dispatch(
            &initial_operation(&h).await,
            1,
            OperationOutcome::Failed,
            1009
        )
        .await
        .unwrap(),
        FencedWrite::Committed
    );
    sqlx::query(
        "INSERT INTO attempts (id, task_id, session_id, reason, started_at)
         VALUES ('other', 'parent-a', 'session-a', 'resume', 1010)",
    )
    .execute(&h.pool)
    .await
    .unwrap();
    stopped.notify_one();
    let result = h
        .orchestrator
        .task_manager()
        .cancel(&TaskId::new("parent-a"), 1011)
        .await;
    assert!(
        matches!(
            result,
            Err(TaskError::Storage(StorageError::Conflict { .. }))
        ),
        "{result:?}"
    );
    assert_no_child_cancellation(&h).await;
    assert_eq!(dispatch_state(&h).await, ("Failed".into(), true, 1));
    let open: bool = sqlx::query_scalar("SELECT ended_at IS NULL FROM attempts WHERE id='other'")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert!(open);
}

#[tokio::test]
async fn cancel_timeout_keeps_the_current_worker_and_suspends_its_task() {
    let (h, _, stopped) = running_parent_with_worker(true).await;
    stopped.notify_one();
    let task = h
        .orchestrator
        .task_manager()
        .cancel(&TaskId::new("parent-a"), 1010)
        .await
        .unwrap();
    assert_eq!(task.status, TaskStatus::NeedsHumanCheck);
    assert_eq!(status(&h, "parent-a").await, TaskStatus::NeedsHumanCheck);
    assert_eq!(dispatch_state(&h).await, ("Executing".into(), false, 0));
    assert!(!h.worktree.removed.load(Ordering::Relaxed));
}

#[tokio::test]
async fn cancel_stop_checks_the_original_descendant_even_if_the_snapshot_changes_back() {
    use std::sync::atomic::AtomicUsize;
    let polling = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let descendant_probed = Arc::new(AtomicBool::new(false));
    let probe: ProcessProbe = {
        let polling = polling.clone();
        let resume = resume.clone();
        let descendant_probed = descendant_probed.clone();
        let roots = AtomicUsize::new(0);
        Arc::new(move |pid, start| {
            if pid == 43 {
                assert_eq!(start, "descendant");
                descendant_probed.store(true, Ordering::Relaxed);
                return Box::pin(async {
                    exhaust_stop_budget().await;
                    Ok(true)
                });
            }
            assert_eq!(pid, 42);
            let index = roots.fetch_add(1, Ordering::Relaxed);
            let resume = resume.clone();
            let polling = polling.clone();
            Box::pin(async move {
                if index < 2 {
                    polling.notify_one();
                    resume.notified().await;
                }
                Ok(index == 0)
            })
        })
    };
    let h = harness_with_probe(6, probe).await;
    seed_siblings(&h).await;
    reserve_worker(&h, 1, 42, 1001).await;
    let manager = h.orchestrator.task_manager();
    let child = TaskId::new("parent-a");
    // Inject out-of-order storage snapshots independently of the evidence writer's fence.
    async fn set_tree(h: &Harness, tree: &'static str, at: i64) {
        let changed = sqlx::query(
            "UPDATE child_processes SET tree_snapshot=?, recorded_at_millis=?
             WHERE child_task_id='parent-a' AND operation_id=?",
        )
        .bind(tree)
        .bind(at)
        .bind(initial_operation(h).await.as_str())
        .execute(&h.pool)
        .await
        .unwrap();
        assert_eq!(changed.rows_affected(), 1);
    }
    let full = r#"[[43,"descendant"]]"#;
    set_tree(&h, full, 1004).await;
    let refresh = async {
        for (tree, at) in [("[]", 1003), (full, 1004)] {
            polling.notified().await;
            set_tree(&h, tree, at).await;
            resume.notify_one();
        }
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(manager.cancel(&child, 1010), refresh)
    })
    .await
    .expect("both root probes must finish");
    assert!(descendant_probed.load(Ordering::Relaxed));
    assert_eq!(result.unwrap().status, TaskStatus::NeedsHumanCheck);
    assert_eq!(status(&h, "parent-a").await, TaskStatus::NeedsHumanCheck);
    assert_eq!(dispatch_state(&h).await, ("Executing".into(), false, 0));
    assert!(!h.worktree.removed.load(Ordering::Relaxed));
}

/// A confirmed stop authorizes `Cancelled`, but the dispatch row is fenced separately. When the
/// dispatch was already finished by another completion, the caller must not be told the
/// cancellation fully succeeded, and the Task must stay in its previous, retryable state.
#[tokio::test]
async fn regression_fenced_out_dispatch_completion_is_reported() {
    use octog::contracts::errors::StorageError;
    use octog::contracts::orchestration::SubTaskRepository;
    use octog::contracts::ports::OperationOutcome;

    let h = harness(6).await;
    seed_siblings(&h).await;
    let child = TaskId::new("parent-a");
    reserve_executing_dispatch(&h).await;

    // Another completion finished the dispatch before the cancel reached it.
    SqliteSubTaskRepository::new(h.pool.clone())
        .complete_dispatch(
            &initial_operation(&h).await,
            1,
            OperationOutcome::Succeeded,
            1005,
        )
        .await
        .unwrap();
    let before = h.tasks.get(&child).await.unwrap();
    let manager = h.orchestrator.task_manager();
    let error = manager.cancel(&child, 1010).await.unwrap_err();
    assert!(
        matches!(
            error,
            octog::contracts::errors::TaskError::Storage(StorageError::Conflict { .. })
        ),
        "{error:?}"
    );
    // A fenced-out dispatch completion rolls the Task transition back: the Task is unchanged
    // and the Operation keeps the state the fence saw.
    assert_eq!(h.tasks.get(&child).await.unwrap(), before);
    assert_eq!(
        persisted_cancel_state(&h).await,
        (TaskStatus::Running, 0, "Succeeded".to_string())
    );
}

/// Startup reconciliation moves every in-flight dispatch to `Unknown` and suspends the child.
/// Once the stop is confirmed, the operator's cancel must still be the way out: the dispatch
/// closes with the Task under the same token instead of being fenced out forever.
#[tokio::test]
async fn regression_confirmed_cancel_closes_a_reconciled_unknown_dispatch() {
    use octog::adapters::storage::sqlite::ledger::SqliteStartupReconciliation;
    use octog::contracts::ports::StartupReconciliation;

    let h = harness(6).await;
    seed_siblings(&h).await;
    reserve_executing_dispatch(&h).await;
    let child = TaskId::new("parent-a");
    SqliteStartupReconciliation::new(h.pool.clone())
        .startup_reconciliation()
        .await
        .unwrap();
    assert_eq!(
        persisted_cancel_state(&h).await,
        (TaskStatus::NeedsHumanCheck, 1, "Unknown".to_string())
    );

    let manager = h.orchestrator.task_manager();
    let task = manager.cancel(&child, 1010).await.unwrap();
    assert_eq!(task.status, TaskStatus::Cancelled);
    assert_eq!(
        persisted_cancel_state(&h).await,
        (TaskStatus::Cancelled, 0, "Cancelled".to_string())
    );
}

/// Reserves a dispatch for `parent-a` and records a stopped worker, the state a confirmed
/// cancel starts from.
async fn reserve_executing_dispatch(h: &Harness) -> OperationId {
    reserve_worker(h, 1, 42, 1001).await
}

async fn persisted_cancel_state(h: &Harness) -> (TaskStatus, i64, String) {
    let open_attempts: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM attempts WHERE task_id = 'parent-a' AND ended_at IS NULL",
    )
    .fetch_one(&h.pool)
    .await
    .unwrap();
    let operation: String = sqlx::query_scalar("SELECT status FROM operations WHERE id = ?")
        .bind(initial_operation(h).await.as_str())
        .fetch_one(&h.pool)
        .await
        .unwrap();
    (status(h, "parent-a").await, open_attempts, operation)
}

/// A confirmed stop commits the Task, the Operation and the Attempt close together.
#[tokio::test]
async fn regression_confirmed_cancel_commits_task_dispatch_and_attempt_together() {
    let h = harness(6).await;
    seed_siblings(&h).await;
    reserve_executing_dispatch(&h).await;
    assert_eq!(
        persisted_cancel_state(&h).await,
        (TaskStatus::Running, 1, "Executing".to_string())
    );

    let manager = h.orchestrator.task_manager();
    let task = manager
        .cancel(&TaskId::new("parent-a"), 1010)
        .await
        .unwrap();
    assert_eq!(task.status, TaskStatus::Cancelled);
    assert_eq!(
        persisted_cancel_state(&h).await,
        (TaskStatus::Cancelled, 0, "Cancelled".to_string())
    );
}

/// The dispatch writes its `dispatch_finished` event after the Operation update and the Attempt
/// close. A failure there, still inside the cancellation transaction, must roll the Task, the
/// dispatch and the Attempt back together.
#[tokio::test]
async fn regression_failed_cancel_commit_leaves_task_dispatch_and_attempt_unchanged() {
    let h = harness(6).await;
    seed_siblings(&h).await;
    reserve_executing_dispatch(&h).await;
    let before = h.tasks.get(&TaskId::new("parent-a")).await.unwrap();
    sqlx::query(
        "CREATE TRIGGER reject_cancel BEFORE INSERT ON task_events
         WHEN NEW.kind = 'dispatch_finished'
         BEGIN SELECT RAISE(ABORT, 'simulate dispatch_finished failure'); END",
    )
    .execute(&h.pool)
    .await
    .unwrap();
    // The Task row, its event and its Outbox row were written before the failing event; the
    // rollback must undo them as well.
    let ledger_rows = |pool: sqlx::SqlitePool| async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT (SELECT COUNT(*) FROM task_events) + (SELECT COUNT(*) FROM outbox)",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let rows_before = ledger_rows(h.pool.clone()).await;

    let manager = h.orchestrator.task_manager();
    assert!(
        manager
            .cancel(&TaskId::new("parent-a"), 1010)
            .await
            .is_err()
    );
    assert_eq!(h.tasks.get(&TaskId::new("parent-a")).await.unwrap(), before);
    assert_eq!(
        persisted_cancel_state(&h).await,
        (TaskStatus::Running, 1, "Executing".to_string())
    );
    assert_eq!(ledger_rows(h.pool.clone()).await, rows_before);
    sqlx::query("DROP TRIGGER reject_cancel")
        .execute(&h.pool)
        .await
        .unwrap();

    // Nothing was half-applied, so the retry completes the same cancellation.
    let task = manager
        .cancel(&TaskId::new("parent-a"), 1011)
        .await
        .unwrap();
    assert_eq!(task.status, TaskStatus::Cancelled);
    assert_eq!(
        persisted_cancel_state(&h).await,
        (TaskStatus::Cancelled, 0, "Cancelled".to_string())
    );
}

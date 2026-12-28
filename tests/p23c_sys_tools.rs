// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! P23-C `sys_*` tools through the production composition root (Issue #11 C-5, C-22, C-23).
//!
//! Every call goes through `Composition::tool_executor()`, the governed executor the service
//! uses: PermissionHandler -> `operations(Executing)` -> `SystemToolRouter` -> orchestrator.
//! Worktree checks pass the resulting IDs directly to the Git and SQLite adapters.
//! They do not start a worker or a brain session.

use std::path::Path;
use std::sync::Arc;

use octog::adapters::engines::acp::descriptor;
use octog::adapters::storage::sqlite::orchestration::SqliteWorktreeRecordStore;
use octog::adapters::worktree::git::{GitChildWorktrees, GitWorktreeAdapter};
use octog::bootstrap::composition_root::{ToolGovernance, build_persistent_with_governance};
use octog::bootstrap::config::Config;
use octog::contracts::errors::StorageError;
use octog::contracts::models::{AttemptId, SessionId, TaskId, TaskStatus, Track};
use octog::contracts::orchestration::{ChildWorktrees, WorktreeRecord, WorktreeRecordStore};
use octog::contracts::ports::{CreateTaskRequest, TaskRepository, ToolCallRequest, ToolExecutor};
use octog::kernel::policy::NamedPolicy;
use octog::kernel::policy_scope::ToolExecutionScope;
use octog::kernel::policy_scope::with_tool_scope;
use octog::kernel::tool_registry::InternalToolRegistry;
use octog::runtime::orchestration::{register_sys_tools, shell_command_is_write_class, tool_names};
use tokio_util::sync::CancellationToken;

type Executor = Arc<dyn ToolExecutor>;

struct Runtime {
    _temp: tempfile::TempDir,
    pool: sqlx::SqlitePool,
    tasks: Arc<octog::adapters::storage::sqlite::ledger::SqliteTaskLedger>,
    tools: Executor,
}

/// Builds the production composition with a named policy that allows exactly `tools`.
async fn runtime(tools: &[&str]) -> Runtime {
    let temp = tempfile::TempDir::new().expect("temp dir");
    let config = Config::new(temp.path());
    let governance =
        ToolGovernance::new().with_policy(NamedPolicy::new("test", tools.iter().copied()));
    let (composition, _publisher) = build_persistent_with_governance(&config, governance)
        .await
        .expect("composition");
    let tools: Executor = composition.tool_executor().expect("tool executor").clone();
    let pool = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        config
            .database_path()
            .display()
            .to_string()
            .replace('\\', "/")
    ))
    .await
    .expect("pool");
    let tasks =
        Arc::new(octog::adapters::storage::sqlite::ledger::SqliteTaskLedger::new(pool.clone()));
    Runtime {
        _temp: temp,
        pool,
        tasks,
        tools,
    }
}

async fn seed(rt: &Runtime, id: &str, status: TaskStatus, attempt: &str) {
    rt.tasks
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
        .execute(&rt.pool)
        .await
        .expect("session");
    sqlx::query(
        "INSERT INTO attempts (id, task_id, session_id, reason, started_at)
         VALUES (?, ?, ?, 'test', 0)",
    )
    .bind(attempt)
    .bind(id)
    .bind(&session)
    .execute(&rt.pool)
    .await
    .expect("attempt");
}

fn scope(task: &str, attempt: &str) -> Arc<ToolExecutionScope> {
    Arc::new(ToolExecutionScope::new(
        TaskId::new(task),
        AttemptId::new(attempt),
        SessionId::new("session-".to_string() + attempt),
        Track::Task,
        ".".to_string(),
        "snap".to_string(),
        None,
        CancellationToken::new(),
    ))
}

async fn call(
    rt: &Runtime,
    task: &str,
    attempt: &str,
    tool: &str,
    arguments: serde_json::Value,
) -> octog::contracts::ports::ToolCallOutcome {
    with_tool_scope(
        scope(task, attempt),
        rt.tools.execute(&ToolCallRequest {
            call_id: "call".to_string(),
            normalized_name: tool.to_string(),
            arguments_json: arguments.to_string(),
        }),
    )
    .await
    .unwrap_or_else(|error| {
        panic!("tool {tool} must produce an outcome through the governed path: {error}")
    })
}

async fn status(rt: &Runtime, id: &str) -> TaskStatus {
    rt.tasks.get(&TaskId::new(id)).await.unwrap().status
}

fn body(outcome: &octog::contracts::ports::ToolCallOutcome) -> serde_json::Value {
    serde_json::from_str(&outcome.output_json).expect("tool output is JSON")
}

/// Every `sys_*` call is ledgered with its Task / Attempt before it runs, and a call the
/// policy does not allow is denied with no `Executing` row (C-22 first clause).
#[tokio::test]
async fn c22_sys_calls_are_ledgered_and_denied_without_policy() {
    let rt = runtime(&[tool_names::SESSION_GET_INFO]).await;
    seed(&rt, "parent", TaskStatus::Running, "a1").await;

    let outcome = call(
        &rt,
        "parent",
        "a1",
        tool_names::SESSION_GET_INFO,
        serde_json::json!({}),
    )
    .await;
    assert!(outcome.ok);
    let rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM operations WHERE tool_name = 'sys_session_get_info'
         AND task_id = 'parent' AND attempt_id = 'a1' AND status = 'Succeeded'",
    )
    .fetch_one(&rt.pool)
    .await
    .unwrap();
    assert_eq!(
        rows, 1,
        "the sys_* call must be ledgered with its Task/Attempt"
    );

    // `sys_read_inbox` is registered but not allowed by the policy: denied before the ledger.
    let denied = with_tool_scope(
        scope("parent", "a1"),
        rt.tools.execute(&ToolCallRequest {
            call_id: "call".to_string(),
            normalized_name: tool_names::READ_INBOX.to_string(),
            arguments_json: "{}".to_string(),
        }),
    )
    .await;
    assert!(matches!(
        denied,
        Err(octog::contracts::errors::ToolError::Denied { .. })
    ));
    let rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM operations WHERE tool_name = 'sys_read_inbox'")
            .fetch_one(&rt.pool)
            .await
            .unwrap();
    assert_eq!(
        rows, 0,
        "a denied call must not reach the ledger or the tool"
    );
}

/// The registry holds exactly the seven P0 tools, all Task-Track-only (RFC §1.5).
#[test]
fn c05_registry_holds_the_seven_sys_tools() {
    let mut registry = InternalToolRegistry::new();
    register_sys_tools(&mut registry);
    let names: Vec<&str> = registry
        .list()
        .iter()
        .map(|spec| spec.name.as_str())
        .collect();
    assert_eq!(
        names,
        tool_names::ALL,
        "the seven P0 tools, ordered by name"
    );
    for spec in registry.list() {
        assert!(
            spec.allows_track(Track::Task),
            "{} must be Task-Track-only",
            spec.name
        );
        assert!(
            !spec.allows_track(Track::Chat),
            "{} must not be a chat tool",
            spec.name
        );
    }
}

/// An unregistered `sys_` name never reaches the MCP proxy or the orchestrator.
#[tokio::test]
async fn c23_unknown_sys_name_is_refused_by_the_router() {
    let rt = runtime(&["sys_*"]).await;
    seed(&rt, "parent", TaskStatus::Running, "a1").await;
    let outcome = call(&rt, "parent", "a1", "sys_merge_pr", serde_json::json!({})).await;
    assert!(!outcome.ok);
}

/// Write-class detection is conservative: only a provable read-only leading program passes.
#[test]
fn c22_shell_write_class_detection_is_conservative() {
    for read_only in ["ls -la", "cat README.md", "rg -n foo src", "pwd", "echo hi"] {
        assert!(
            !shell_command_is_write_class(read_only),
            "{read_only} is read-only"
        );
    }
    for write in [
        "rm -rf out",
        "git push --force",
        "ls && rm x",
        "cat a > b",
        "echo `id`",
        "echo $(id)",
        "",
        "touch x",
        "C:\\Windows\\System32\\cmd.exe /c dir",
    ] {
        assert!(
            shell_command_is_write_class(write),
            "{write} is write-class"
        );
    }
}

/// `sys_session_get_history` addresses only descendants: the caller's own Task and a Task
/// outside its subtree are refused before any event is read.
#[tokio::test]
async fn c05_history_is_restricted_to_descendants() {
    let rt = runtime(&[tool_names::SESSION_GET_HISTORY]).await;
    seed(&rt, "parent", TaskStatus::Running, "a1").await;
    let own = call(
        &rt,
        "parent",
        "a1",
        tool_names::SESSION_GET_HISTORY,
        serde_json::json!({ "task_id": "parent" }),
    )
    .await;
    assert!(!own.ok, "the caller's own Task is not addressable");
    let stranger = call(
        &rt,
        "parent",
        "a1",
        tool_names::SESSION_GET_HISTORY,
        serde_json::json!({ "task_id": "stranger" }),
    )
    .await;
    assert!(
        !stranger.ok,
        "a Task outside the subtree is not addressable"
    );
}

/// `sys_session_create` refuses an undeclared agent and a `config_path` custom sub-agent
/// (RFC §1.5), with no child created.
#[tokio::test]
async fn c05_session_create_refuses_unknown_agent_and_config_path() {
    let rt = runtime(&[tool_names::SESSION_CREATE]).await;
    seed(&rt, "parent", TaskStatus::Running, "a1").await;
    let unknown = call(
        &rt,
        "parent",
        "a1",
        tool_names::SESSION_CREATE,
        serde_json::json!({ "agent": "ghost", "title": "t", "message": "m" }),
    )
    .await;
    assert!(!unknown.ok);
    let config_path = call(
        &rt,
        "parent",
        "a1",
        tool_names::SESSION_CREATE,
        serde_json::json!({ "agent": "reviewer", "title": "t", "message": "m", "config_path": "x.yaml" }),
    )
    .await;
    assert!(
        !config_path.ok,
        "config_path has no representation and is rejected"
    );
    let children: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM subtasks")
        .fetch_one(&rt.pool)
        .await
        .unwrap();
    assert_eq!(children, 0, "a refused create must leave no child");
}

/// `sys_cancel_task` writes `Cancelled` only when the stop evidence is confirmed. A child
/// that was never dispatched has nothing alive, so it is cancelled; an already terminal
/// Task is left untouched (C-09 / C-18 rule through the tool path).
#[tokio::test]
async fn c09_cancel_writes_terminal_only_after_stop_evidence() {
    let rt = runtime(&[tool_names::CANCEL_TASK, tool_names::SESSION_CREATE]).await;
    seed(&rt, "parent", TaskStatus::Running, "a1").await;
    let created = call(
        &rt,
        "parent",
        "a1",
        tool_names::SESSION_CREATE,
        serde_json::json!({ "agent": "reviewer", "title": "worker", "message": "m" }),
    )
    .await;
    // No agent directory is configured: the create is refused, so seed the child directly.
    assert!(!created.ok);
    rt.tasks
        .create(CreateTaskRequest {
            task_id: TaskId::new("parent-worker"),
            status: TaskStatus::Queued,
            created_at_millis: 0,
        })
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO subtasks (task_id, parent_task_id, parent_attempt_id, root_task_id, title, agent, purpose, snapshot_hash, prompt, created_at_millis)
         VALUES ('parent-worker', 'parent', 'a1', 'parent', 'worker', 'reviewer', 'implement', 'snap', 'm', 0)",
    )
    .execute(&rt.pool)
    .await
    .unwrap();

    let cancelled = call(
        &rt,
        "parent",
        "a1",
        tool_names::CANCEL_TASK,
        serde_json::json!({ "task_id": "parent-worker" }),
    )
    .await;
    assert!(cancelled.ok);
    assert_eq!(body(&cancelled)["outcome"], "cancelled");
    assert_eq!(status(&rt, "parent-worker").await, TaskStatus::Cancelled);

    let again = call(
        &rt,
        "parent",
        "a1",
        tool_names::CANCEL_TASK,
        serde_json::json!({ "task_id": "parent-worker" }),
    )
    .await;
    assert_eq!(body(&again)["outcome"], "already-terminal");
}

const ROOT_YAML: &str = "spec_version: 1\nname: root\ndescription: brain\nspawn: true\nexecutor:\n  type: acp\n  config:\n    harness: claude-sdk\nprompt: brain\nasync: true\ncancellable: true\ntimers: false\nos_env:\n  cwd: .\n";
const WORKER_YAML: &str = "spec_version: 1\nname: worker\ndescription: worker\nexecutor:\n  type: acp\n  config:\n    harness: codex-native\nprompt: worker\nos_env:\n  cwd: .\n";
/// An agent directory with one spawnable `worker` peer, plus the YAML that declares it.
///
/// `with_grant` controls whether the YAML also declares the standing authorization; C-11 needs
/// the directory declared and the grant absent, which cannot be produced by editing lines of a
/// YAML document.
fn agent_directory(with_grant: bool) -> (tempfile::TempDir, String) {
    let dir = tempfile::TempDir::new().expect("agent dir");
    let root = dir.path().join("agents");
    std::fs::create_dir_all(root.join("worker")).expect("mkdir");
    std::fs::write(dir.path().join("config.yaml"), ROOT_YAML).expect("root yaml");
    std::fs::write(root.join("worker/config.yaml"), WORKER_YAML).expect("worker yaml");
    let agent_dir = dir.path().display().to_string().replace('\\', "/");
    let grant = if with_grant {
        concat!(
            "  standing_authorization_purpose: implement\n",
            "  standing_authorization_tools:\n",
            "    - sys_session_send\n",
            "    - sys_session_create\n",
            "  standing_authorization_ttl_secs: 3600\n",
        )
    } else {
        ""
    };
    let yaml = format!(
        concat!("agent_defaults:\n", "  agent_dir: '{dir}'\n", "{grant}"),
        dir = agent_dir,
        grant = grant
    );
    (dir, yaml)
}

async fn runtime_with_agents(tools: &[&str]) -> (Runtime, tempfile::TempDir) {
    // The directory guard must outlive the composition build: it holds the agent files.
    let (agents, yaml) = agent_directory(true);
    let temp = tempfile::TempDir::new().expect("temp dir");
    let config = Config::new(temp.path())
        .with_signal_sources_yaml(&yaml)
        .expect("config");
    let governance =
        ToolGovernance::new().with_policy(NamedPolicy::new("test", tools.iter().copied()));
    let (composition, _publisher) = build_persistent_with_governance(&config, governance)
        .await
        .expect("composition");
    let tools: Executor = composition.tool_executor().expect("tool executor").clone();
    let pool = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        config
            .database_path()
            .display()
            .to_string()
            .replace('\\', "/")
    ))
    .await
    .expect("pool");
    let tasks =
        Arc::new(octog::adapters::storage::sqlite::ledger::SqliteTaskLedger::new(pool.clone()));
    (
        Runtime {
            _temp: temp,
            pool,
            tasks,
            tools,
        },
        agents,
    )
}

/// `sys_session_send` creates the child slot with the declared agent's harness and charges
/// the parent Attempt quota; the 7th send is refused (C-01 / C-03 through production wiring).
#[tokio::test]
async fn c05_session_send_creates_child_through_production_wiring() {
    let (rt, _agents) = runtime_with_agents(&[tool_names::SESSION_SEND]).await;
    seed(&rt, "parent", TaskStatus::Running, "a1").await;
    let mut child_id = String::new();
    for attempt in 1..=6 {
        let outcome = call(
            &rt,
            "parent",
            "a1",
            tool_names::SESSION_SEND,
            serde_json::json!({ "agent": "worker", "title": "review", "message": "m" }),
        )
        .await;
        assert!(outcome.ok, "send {attempt} must succeed");
        let value = body(&outcome);
        assert_eq!(value["engine_id"], "codex-native");
        assert_eq!(
            value["quota_used"], attempt,
            "each send charges the parent Attempt"
        );
        child_id = value["child_task_id"].as_str().unwrap().to_string();
    }
    assert_eq!(status(&rt, &child_id).await, TaskStatus::Queued);
    let seventh = call(
        &rt,
        "parent",
        "a1",
        tool_names::SESSION_SEND,
        serde_json::json!({ "agent": "worker", "title": "other", "message": "m" }),
    )
    .await;
    assert!(
        !seventh.ok,
        "the 7th dispatch of one parent Attempt is refused"
    );
}

/// `sys_session_create` starts a child from an operator-admitted agent id, shares the quota
/// with `sys_session_send`, and reports the worker as queued for the scheduler.
#[tokio::test]
async fn c05_session_create_starts_a_declared_agent() {
    let (rt, _agents) =
        runtime_with_agents(&[tool_names::SESSION_CREATE, tool_names::SESSION_SEND]).await;
    seed(&rt, "parent", TaskStatus::Running, "a1").await;
    let sent = call(
        &rt,
        "parent",
        "a1",
        tool_names::SESSION_SEND,
        serde_json::json!({ "agent": "worker", "title": "a", "message": "m" }),
    )
    .await;
    assert_eq!(body(&sent)["quota_used"], 1);
    let created = call(
        &rt,
        "parent",
        "a1",
        tool_names::SESSION_CREATE,
        serde_json::json!({ "agent": "worker", "title": "b", "message": "m" }),
    )
    .await;
    assert!(created.ok);
    let value = body(&created);
    assert_eq!(
        value["quota_used"], 2,
        "create shares the dispatch quota with send (D5)"
    );
    assert_eq!(value["engine_id"], "codex-native");
    assert_eq!(value["worker_start"], "queued");
    let child = value["child_task_id"].as_str().unwrap();
    assert_eq!(status(&rt, child).await, TaskStatus::Queued);
}

/// `sys_session_get_info` reports every declared agent and the harness it resolves to.
#[tokio::test]
async fn c05_get_info_reports_declared_agents_and_harnesses() {
    let (rt, _agents) = runtime_with_agents(&[tool_names::SESSION_GET_INFO]).await;
    seed(&rt, "parent", TaskStatus::Running, "a1").await;
    let outcome = call(
        &rt,
        "parent",
        "a1",
        tool_names::SESSION_GET_INFO,
        serde_json::json!({}),
    )
    .await;
    let value = body(&outcome);
    assert_eq!(value["spawnable_agents"], serde_json::json!(["worker"]));
    assert_eq!(value["agent_harnesses"][0]["agent"], "worker");
    assert_eq!(value["agent_harnesses"][0]["harness"], "codex-native");
    assert_eq!(value["brain_readiness"], false);
    let configured = value["configured_harnesses"].as_object().unwrap();
    assert_eq!(configured.len(), 2);
    for key in ["claude-native", "codex-native"] {
        assert!(matches!(
            configured[key].as_str(),
            Some("binary-missing" | "needs-auth" | "version-too-low")
        ));
    }
    let rows = value["declared_package_harnesses"].as_object().unwrap();
    assert_eq!(rows.len(), 2);
    for &key in descriptor::READINESS_KEYS {
        assert!(matches!(
            rows[key].as_str(),
            Some("binary-missing" | "needs-auth" | "version-too-low")
        ));
    }
}

/// `sys_session_get_history` returns the real event history of a descendant.
#[tokio::test]
async fn c05_history_returns_descendant_events() {
    let (rt, _agents) =
        runtime_with_agents(&[tool_names::SESSION_SEND, tool_names::SESSION_GET_HISTORY]).await;
    seed(&rt, "parent", TaskStatus::Running, "a1").await;
    let sent = call(
        &rt,
        "parent",
        "a1",
        tool_names::SESSION_SEND,
        serde_json::json!({ "agent": "worker", "title": "hist", "message": "m" }),
    )
    .await;
    let child = body(&sent)["child_task_id"].as_str().unwrap().to_string();
    // The child was created `Queued`: its creation is the first event of its own history.
    sqlx::query("INSERT INTO task_events (task_id, seq, kind, payload, created_at) VALUES (?, 1, 'child_created', '{}', 0)")
        .bind(&child)
        .execute(&rt.pool)
        .await
        .unwrap();
    let history = call(
        &rt,
        "parent",
        "a1",
        tool_names::SESSION_GET_HISTORY,
        serde_json::json!({ "task_id": child }),
    )
    .await;
    assert!(history.ok);
    let events = body(&history);
    assert_eq!(events[0]["kind"], "child_created");
}

/// C-22: a read-only shell command runs through the governed boundary and returns output.
#[tokio::test]
async fn c22_read_only_shell_command_runs() {
    let (rt, _agents) = runtime_with_agents(&[tool_names::OS_SHELL]).await;
    seed(&rt, "parent", TaskStatus::Running, "a1").await;
    let command = "echo octog-shell-ok";
    let outcome = call(
        &rt,
        "parent",
        "a1",
        tool_names::OS_SHELL,
        serde_json::json!({ "command": command }),
    )
    .await;
    assert!(outcome.ok, "a read-only command runs");
    let value = body(&outcome);
    assert!(value["ok"].as_bool().unwrap());
    assert!(value["stdout"].as_str().unwrap().contains("octog-shell-ok"));
    let rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM operations WHERE tool_name = 'sys_os_shell' AND status = 'Succeeded'",
    )
    .fetch_one(&rt.pool)
    .await
    .unwrap();
    assert_eq!(rows, 1, "the shell command is ledgered");
}

/// C-22 / C-23: a write-class command is denied with zero execution when the caller runs
/// under a read-only purpose, even if the policy allows the tool.
#[tokio::test]
async fn c23_write_class_shell_is_denied_under_read_only_purpose() {
    let (rt, _agents) =
        runtime_with_agents(&[tool_names::OS_SHELL, tool_names::SESSION_SEND]).await;
    seed(&rt, "parent", TaskStatus::Running, "a1").await;
    let sent = call(
        &rt,
        "parent",
        "a1",
        tool_names::SESSION_SEND,
        serde_json::json!({ "agent": "worker", "title": "reviewer", "message": "m" }),
    )
    .await;
    let reviewer = body(&sent)["child_task_id"].as_str().unwrap().to_string();
    // The child runs as a reviewer: `review` is read-only.
    sqlx::query("UPDATE subtasks SET purpose = 'review' WHERE task_id = ?")
        .bind(&reviewer)
        .execute(&rt.pool)
        .await
        .unwrap();
    // The child already exists (Queued): move it to Running and give it an Attempt so it
    // can issue a tool call of its own.
    sqlx::query("UPDATE tasks SET status = 'running' WHERE id = ?")
        .bind(&reviewer)
        .execute(&rt.pool)
        .await
        .unwrap();
    let session = "session-r1";
    sqlx::query("INSERT INTO sessions (id, created_at) VALUES (?, 0)")
        .bind(session)
        .execute(&rt.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO attempts (id, task_id, session_id, reason, started_at)
         VALUES ('r1', ?, ?, 'test', 0)",
    )
    .bind(&reviewer)
    .bind(session)
    .execute(&rt.pool)
    .await
    .unwrap();

    let marker = std::env::temp_dir().join(format!("octog-c23-{}.txt", std::process::id()));
    let write = format!("echo pwned > \"{}\"", marker.display());
    let outcome = call(
        &rt,
        &reviewer,
        "r1",
        tool_names::OS_SHELL,
        serde_json::json!({ "command": write }),
    )
    .await;
    assert!(
        !outcome.ok,
        "a write-class command under `review` is denied"
    );
    assert!(
        !marker.exists(),
        "a denied command must have zero side effects"
    );
    let _ = std::fs::remove_file(&marker);
    let rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM operations WHERE tool_name = 'sys_os_shell' AND task_id = ? AND status = 'Succeeded'",
    )
    .bind(&reviewer)
    .fetch_one(&rt.pool)
    .await
    .unwrap();
    assert_eq!(rows, 0, "the denied command never ran");
}

/// C-23: a child spawned by a read-only child is denied at the octog boundary. The `review`
/// child inherits its parent's grant? No: its dispatch is decided against the caller's own
/// purpose (`review`), so it can never start an `implement` child. Nothing is created.
#[tokio::test]
async fn c23_read_only_child_cannot_spawn_an_implement_child() {
    let (rt, _agents) =
        runtime_with_agents(&[tool_names::SESSION_SEND, tool_names::SESSION_GET_HISTORY]).await;
    seed(&rt, "parent", TaskStatus::Running, "a1").await;
    let sent = call(
        &rt,
        "parent",
        "a1",
        tool_names::SESSION_SEND,
        serde_json::json!({ "agent": "worker", "title": "reviewer", "message": "m" }),
    )
    .await;
    assert!(sent.ok, "the implement parent may dispatch");
    let reviewer = body(&sent)["child_task_id"].as_str().unwrap().to_string();
    // The child runs as a reviewer: `review` is read-only.
    sqlx::query("UPDATE subtasks SET purpose = 'review' WHERE task_id = ?")
        .bind(&reviewer)
        .execute(&rt.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE tasks SET status = 'running' WHERE id = ?")
        .bind(&reviewer)
        .execute(&rt.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO sessions (id, created_at) VALUES ('session-r1', 0)")
        .execute(&rt.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO attempts (id, task_id, session_id, reason, started_at)
         VALUES ('r1', ?, 'session-r1', 'test', 0)",
    )
    .bind(&reviewer)
    .execute(&rt.pool)
    .await
    .unwrap();

    let grandchild = call(
        &rt,
        &reviewer,
        "r1",
        tool_names::SESSION_SEND,
        serde_json::json!({ "agent": "worker", "title": "impl", "message": "m" }),
    )
    .await;
    assert!(
        !grandchild.ok,
        "a read-only child cannot spawn an implement child"
    );
    let children: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM subtasks WHERE parent_task_id = ?")
            .bind(&reviewer)
            .fetch_one(&rt.pool)
            .await
            .unwrap();
    assert_eq!(children, 0, "a denied dispatch creates nothing");
}

/// Without a declared operator standing authorization nothing may dispatch: fail-closed,
/// with no grant row, no child and no quota consumed.
#[tokio::test]
async fn c11_no_operator_grant_means_no_dispatch() {
    let temp = tempfile::TempDir::new().expect("temp dir");
    // The directory guard must outlive the composition build: it holds the agent files.
    let (agent_dir_guard, yaml) = agent_directory(false);
    let config = Config::new(temp.path())
        .with_signal_sources_yaml(&yaml)
        .expect("config");
    assert!(config.standing_authorization().is_none());
    let governance =
        ToolGovernance::new().with_policy(NamedPolicy::new("test", [tool_names::SESSION_SEND]));
    let (composition, _publisher) = build_persistent_with_governance(&config, governance)
        .await
        .expect("composition");
    let tools: Executor = composition.tool_executor().expect("tool executor").clone();
    let pool = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        config
            .database_path()
            .display()
            .to_string()
            .replace('\\', "/")
    ))
    .await
    .expect("pool");
    let rt = Runtime {
        _temp: temp,
        pool: pool.clone(),
        tasks: Arc::new(
            octog::adapters::storage::sqlite::ledger::SqliteTaskLedger::new(pool.clone()),
        ),
        tools,
    };
    seed(&rt, "parent", TaskStatus::Running, "a1").await;
    let outcome = with_tool_scope(
        scope("parent", "a1"),
        rt.tools.execute(&ToolCallRequest {
            call_id: "call".to_string(),
            normalized_name: tool_names::SESSION_SEND.to_string(),
            arguments_json: r#"{ "agent": "worker", "title": "t", "message": "m" }"#.to_string(),
        }),
    )
    .await
    .expect("the governed path returns an outcome");
    assert!(!outcome.ok, "no dispatch without an operator grant");
    let grants: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM standing_authorizations")
        .fetch_one(&pool)
        .await
        .unwrap();
    let children: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM subtasks")
        .fetch_one(&pool)
        .await
        .unwrap();
    let used: i64 = sqlx::query_scalar("SELECT COALESCE(SUM(used), 0) FROM dispatch_quota")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!((grants, children, used), (0, 0, 0));
    drop(agent_dir_guard);
}

fn git(repo: &Path, args: &[&str]) -> String {
    let mut command = std::process::Command::new("git");
    command.env_clear();
    for key in ["PATH", "SystemRoot", "TEMP", "TMP"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let output = command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", repo.join("empty-config"))
        .current_dir(repo)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn git_adapter(dir: &Path) -> GitWorktreeAdapter {
    let source = dir.join("source");
    std::fs::create_dir(&source).unwrap();
    git(&source, &["init", "-q"]);
    git(
        &source,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-qm",
            "initial",
        ],
    );
    GitWorktreeAdapter::new(source, dir.join("worktrees"))
}

fn worktrees(adapter: GitWorktreeAdapter, pool: &sqlx::SqlitePool) -> GitChildWorktrees {
    GitChildWorktrees::new(
        adapter,
        Arc::new(SqliteWorktreeRecordStore::new(pool.clone())),
        Arc::new(|| 1),
    )
}

async fn check_child_reopen(parent_length: usize, title: &str, tool: &str) {
    let (rt, _agents) = runtime_with_agents(&[tool]).await;
    let parent = "p".repeat(parent_length);
    seed(&rt, &parent, TaskStatus::Running, "a1").await;
    let outcome = call(
        &rt,
        &parent,
        "a1",
        tool,
        serde_json::json!({ "agent": "worker", "title": title, "message": "m" }),
    )
    .await;
    assert!(outcome.ok);
    let child = body(&outcome)["child_task_id"].as_str().unwrap().to_owned();
    assert!(TaskId::new(&child).is_valid());
    if parent_length + 1 + title.len() == 255 {
        assert_eq!(child, format!("{parent}-{title}"));
    }
    assert_eq!(status(&rt, &child).await, TaskStatus::Queued);
    let child = TaskId::new(child);
    let dir = rt._temp;
    let adapter = git_adapter(dir.path());
    let trees = worktrees(adapter.clone(), &rt.pool);
    let path = trees
        .ensure(&child, None)
        .await
        .expect("allocate child worktree");
    assert_eq!(trees.ensure(&child, None).await.unwrap(), path);
    let record = SqliteWorktreeRecordStore::new(rt.pool.clone())
        .get(&child)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.path, path);
    let name = Path::new(&path).file_name().unwrap().to_str().unwrap();
    assert!(name.len() <= 128 && name.is_ascii());
    assert_eq!(record.branch, format!("octog/child/{name}"));
    assert_eq!(
        git(Path::new(&path), &["branch", "--show-current"]),
        record.branch
    );
    assert!(trees.state_of(&child).await.unwrap().clean);
    drop(trees);
    rt.pool.close().await;
    drop(rt.tools);
    drop(rt.tasks);
    let config = Config::new(dir.path());
    octog::bootstrap::build_persistent(&config)
        .await
        .expect("reopen after creating a child");
    let pool = octog::adapters::storage::sqlite::open(&config.database_path())
        .await
        .unwrap();
    let trees = worktrees(adapter, &pool);
    assert_eq!(trees.ensure(&child, None).await.unwrap(), path);
    let used: i64 =
        sqlx::query_scalar("SELECT used FROM dispatch_quota WHERE parent_attempt_id='a1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(used, 1, "worktree retries must not charge another send");
    trees.remove(&child).await.unwrap();
    assert!(!trees.exists(&child).await.unwrap());
    assert!(!Path::new(&path).exists());
    pool.close().await;
}

#[tokio::test]
async fn polly_and_unicode_titles_reuse_their_worktrees_after_reopen() {
    for title in ["explore-ci-flake", "\u{4f60}\u{597d}", "simple"] {
        check_child_reopen(6, title, tool_names::SESSION_SEND).await;
    }
}

#[tokio::test]
async fn legacy_worktree_is_reused_and_isolated_from_a_case_variant() {
    let rt = runtime(&[tool_names::SESSION_SEND]).await;
    let adapter = git_adapter(rt._temp.path());
    let old = TaskId::new("parent-worker");
    let new = TaskId::new("Parent-worker");
    seed(&rt, old.as_str(), TaskStatus::Running, "old").await;
    seed(&rt, new.as_str(), TaskStatus::Running, "new").await;
    let legacy = adapter
        .create(old.as_str(), "octog/child/parent-worker")
        .unwrap();
    let path = legacy.path.to_str().unwrap();
    SqliteWorktreeRecordStore::new(rt.pool.clone())
        .insert(
            &old,
            WorktreeRecord {
                path: path.to_owned(),
                branch: legacy.branch,
            },
            "",
            1,
        )
        .await
        .unwrap();

    let trees = worktrees(adapter, &rt.pool);
    assert_eq!(trees.ensure(&old, None).await.unwrap(), path);
    let other = trees.ensure(&new, None).await.unwrap();
    assert!(!other.eq_ignore_ascii_case(path));
    trees.remove(&new).await.unwrap();
    assert!(trees.state_of(&old).await.unwrap().clean);
    // Git retains the branch after cleanup. Never reset it to create a new checkout.
    assert!(trees.ensure(&new, None).await.is_err());
    assert!(!trees.exists(&new).await.unwrap());
    trees.remove(&old).await.unwrap();
    assert!(!legacy.path.exists());
}

#[tokio::test]
async fn invalid_child_id_cannot_reuse_a_recorded_worktree() {
    let rt = runtime(&[tool_names::SESSION_SEND]).await;
    let child = TaskId::new("legacy__child");
    seed(&rt, child.as_str(), TaskStatus::Running, "legacy").await;
    let adapter = git_adapter(rt._temp.path());
    let legacy = adapter
        .create(child.as_str(), "octog/child/legacy__child")
        .unwrap();
    let record = WorktreeRecord {
        path: legacy.path.to_str().unwrap().to_owned(),
        branch: legacy.branch,
    };
    let records = SqliteWorktreeRecordStore::new(rt.pool.clone());
    records.insert(&child, record.clone(), "", 1).await.unwrap();
    let trees = worktrees(adapter, &rt.pool);
    let before = trees.state_of(&child).await.unwrap();

    assert!(matches!(
        trees.ensure(&child, None).await,
        Err(StorageError::Corrupt { .. })
    ));
    assert_eq!(records.get(&child).await.unwrap(), Some(record));
    assert_eq!(trees.state_of(&child).await.unwrap(), before);
}

#[tokio::test]
async fn invalid_legacy_child_cannot_reserve_a_worker_dispatch() {
    use octog::adapters::agent_spec::AgentDirectory;
    use octog::adapters::engines::acp::worker::LocalWorkerLauncher;
    use octog::adapters::storage::sqlite::orchestration::{
        LocalProcessProbe, SqliteAgentInbox, SqliteParentWaitRepository, SqliteProcessStopEvidence,
        SqliteStandingAuthorizationStore, SqliteSubTaskRepository,
    };
    use octog::contracts::orchestration::LaunchCommand;
    use octog::runtime::orchestration::{OrchestrationPorts, SubTaskOrchestrator, ToolRefusal};

    let (rt, agents) = runtime_with_agents(&[tool_names::SESSION_SEND]).await;
    seed(&rt, "parent", TaskStatus::Running, "a1").await;
    // Restore a historical slot without using the current child creation validator.
    let child = TaskId::new("legacy__child");
    sqlx::query("INSERT INTO tasks(id,status,created_at,updated_at) VALUES (?, 'queued', 0, 0)")
        .bind(child.as_str())
        .execute(&rt.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO subtasks (task_id, parent_task_id, parent_attempt_id, root_task_id, title,
                               agent, purpose, snapshot_hash, created_at_millis)
         VALUES (?, 'parent', 'a1', 'parent', 'slot', 'worker', 'implement', 'snap', 0)",
    )
    .bind(child.as_str())
    .execute(&rt.pool)
    .await
    .unwrap();
    let launcher = Arc::new(LocalWorkerLauncher::new([(
        "codex-native".into(),
        LaunchCommand {
            executable: rt._temp.path().join("never-launch").display().to_string(),
            arguments: vec![],
            env_allowlist: vec![],
            vendor: None,
        },
    )]));
    let trees = worktrees(git_adapter(rt._temp.path()), &rt.pool);
    for allocation in [Some(Arc::new(trees) as Arc<dyn ChildWorktrees>), None] {
        let orchestrator = SubTaskOrchestrator::new(
            Arc::new(SqliteSubTaskRepository::new(rt.pool.clone())),
            Arc::new(SqliteAgentInbox::new(rt.pool.clone())),
            Arc::new(SqliteParentWaitRepository::new(rt.pool.clone())),
            rt.tasks.clone(),
            OrchestrationPorts {
                agents: Arc::new(AgentDirectory::load(agents.path()).unwrap()),
                stops: Arc::new(SqliteProcessStopEvidence::new(
                    rt.pool.clone(),
                    LocalProcessProbe::boxed(),
                )),
                auth: Arc::new(SqliteStandingAuthorizationStore::new(rt.pool.clone())),
                worktrees: allocation,
                launcher: Some(launcher.clone()),
                baselines: None,
            },
            Arc::new(|| 1_000),
        );
        let result = orchestrator.spawn_worker(&child, None).await;
        assert_eq!(status(&rt, child.as_str()).await, TaskStatus::Queued);
        assert!(matches!(
            result,
            Err(ToolRefusal::Storage(StorageError::Corrupt { .. }))
        ));
        let rows: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM attempts WHERE task_id = ?) +
                    (SELECT count(*) FROM dispatches) + (SELECT count(*) FROM operations)",
        )
        .bind(child.as_str())
        .fetch_one(&rt.pool)
        .await
        .unwrap();
        assert_eq!(rows, 0, "a rejected slot must not consume a dispatch");
    }
}

#[tokio::test]
async fn invalid_child_id_cannot_allocate_a_worktree() {
    let rt = runtime(&[tool_names::SESSION_SEND]).await;
    let trees = worktrees(git_adapter(rt._temp.path()), &rt.pool);
    for invalid in ["../other", "a__b", &"x".repeat(TaskId::MAX_BYTES + 1)] {
        assert!(matches!(
            trees.ensure(&TaskId::new(invalid), None).await,
            Err(StorageError::Corrupt { .. })
        ));
    }
    assert!(!rt._temp.path().join("worktrees").exists());
}

#[tokio::test]
async fn child_at_limit_can_reopen() {
    check_child_reopen(248, "worker", tool_names::SESSION_SEND).await;
}

#[tokio::test]
async fn send_with_long_title_survives_reopen() {
    check_child_reopen(6, &"x".repeat(249), tool_names::SESSION_SEND).await;
}

#[tokio::test]
async fn create_with_long_parent_survives_reopen() {
    check_child_reopen(249, "worker", tool_names::SESSION_CREATE).await;
}

#[tokio::test]
async fn distinct_titles_create_distinct_slots() {
    let (rt, _agents) = runtime_with_agents(&[tool_names::SESSION_SEND]).await;
    seed(&rt, "parent", TaskStatus::Running, "a1").await;
    let trees = worktrees(git_adapter(rt._temp.path()), &rt.pool);
    let mut paths = std::collections::BTreeSet::new();
    for title in [
        "review api",
        "review-api",
        "\u{4f60}\u{597d}",
        "\u{4e16}\u{754c}",
        "review api",
    ] {
        let outcome = call(
            &rt,
            "parent",
            "a1",
            tool_names::SESSION_SEND,
            serde_json::json!({ "agent": "worker", "title": title, "message": "m" }),
        )
        .await;
        assert!(outcome.ok, "{title} refused: {}", outcome.output_json);
        let child = TaskId::new(body(&outcome)["child_task_id"].as_str().unwrap());
        paths.insert(trees.ensure(&child, None).await.unwrap());
    }
    assert_eq!(paths.len(), 4);
    let slots: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM subtasks WHERE parent_task_id='parent'")
            .fetch_one(&rt.pool)
            .await
            .unwrap();
    assert_eq!(slots, 4);
}

#[tokio::test]
async fn new_slot_does_not_collide_with_a_legacy_normalized_title() {
    let (rt, _agents) = runtime_with_agents(&[tool_names::SESSION_SEND]).await;
    seed(&rt, "parent", TaskStatus::Running, "a1").await;
    // Before the ID fix, "Review" and "review" both mapped to parent-review.
    rt.tasks
        .create(CreateTaskRequest {
            task_id: TaskId::new("parent-review"),
            status: TaskStatus::Queued,
            created_at_millis: 1,
        })
        .await
        .unwrap();
    sqlx::query("INSERT INTO subtasks (task_id, parent_task_id, parent_attempt_id, root_task_id,
         title, agent, purpose, snapshot_hash, prompt, created_at_millis)
         VALUES ('parent-review','parent','a1','parent','Review','worker','implement','snap','m',1)")
        .execute(&rt.pool).await.unwrap();
    let mut ids = Vec::new();
    for title in ["Review", "review", "review"] {
        let outcome = call(
            &rt,
            "parent",
            "a1",
            tool_names::SESSION_SEND,
            serde_json::json!({"agent":"worker","title":title,"message":"m"}),
        )
        .await;
        assert!(outcome.ok, "{title} refused: {}", outcome.output_json);
        ids.push(body(&outcome)["child_task_id"].as_str().unwrap().to_owned());
    }
    assert_eq!(ids[0], "parent-review");
    assert_ne!(ids[0], ids[1]);
    assert_eq!(ids[1], ids[2]);
}

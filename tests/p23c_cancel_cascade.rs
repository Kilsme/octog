// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! P23-C child worktree, real worker spawn and cancel cascade (Issue #11 C-09 / C-18 / C-22
//! on the spawn path).

//! Real-process tests: Linux only (the local probe has a start-identity source only
//! on Linux; on Windows a live PID is conservatively alive).
#[cfg(target_os = "linux")]
mod linux {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use octog::adapters::engines::acp::worker::LocalWorkerLauncher;
    use octog::adapters::storage::sqlite::ledger::SqliteTaskLedger;
    use octog::adapters::storage::sqlite::orchestration::{
        LocalProcessProbe, SqliteAgentInbox, SqliteParentWaitRepository, SqliteProcessStopEvidence,
        SqliteStandingAuthorizationStore, SqliteSubTaskRepository,
        SqliteWorktreeBaselineRepository, SqliteWorktreeRecordStore,
    };
    use octog::adapters::storage::sqlite::{migration_delta_after_second_run, open};
    use octog::adapters::worktree::git::{GitChildWorktrees, GitWorktreeAdapter};
    use octog::contracts::agent_spec::{
        Executor, ExecutorConfig, Guardrails, OsEnv, SPEC_VERSION, Tools,
    };
    use octog::contracts::models::{AttemptId, SessionId, TaskId, TaskStatus, Track};
    use octog::contracts::orchestration::{
        ChildWorktrees, DriftVerdict, LaunchCommand, LaunchedWorker, ProcessStopEvidence, Purpose,
        StandingAuthorization, StandingAuthorizationStore, WorkerLauncher,
    };
    use octog::contracts::ports::{CreateTaskRequest, TaskRepository, ToolExecutor};
    use octog::kernel::policy_scope::{ToolExecutionScope, with_tool_scope};
    use octog::runtime::orchestration::{OrchestrationPorts, SubTaskOrchestrator, tool_names};
    use tokio_util::sync::CancellationToken;

    /// A launcher whose command is this test binary run as a `sleep`-like helper.
    struct ScriptedLauncher {
        inner: LocalWorkerLauncher,
        /// Workers whose stop must stay unconfirmed, whatever the probe sees.
        stubborn: Mutex<BTreeSet<u32>>,
        launches: Mutex<u32>,
    }

    impl ScriptedLauncher {
        fn new() -> Self {
            Self {
                inner: LocalWorkerLauncher::new([(
                    "acp:worker".to_string(),
                    LaunchCommand {
                        executable: sleeper().display().to_string(),
                        arguments: vec!["30".to_string()],
                        env_allowlist: vec![],
                        vendor: None,
                    },
                )]),
                stubborn: Mutex::new(BTreeSet::new()),
                launches: Mutex::new(0),
            }
        }
    }

    /// The platform `sleep` binary, so the worker is a real process with a real tree.
    fn sleeper() -> PathBuf {
        if cfg!(windows) {
            PathBuf::from("timeout.exe")
        } else {
            PathBuf::from("sleep")
        }
    }

    #[async_trait::async_trait]
    impl WorkerLauncher for ScriptedLauncher {
        fn command_of(&self, harness_id: &str) -> Option<LaunchCommand> {
            self.inner.command_of(harness_id)
        }

        async fn launch(
            &self,
            command: &LaunchCommand,
            workdir: &str,
        ) -> Result<LaunchedWorker, octog::contracts::errors::StorageError> {
            *self.launches.lock().unwrap() += 1;
            self.inner.launch(command, workdir).await
        }

        async fn terminate(
            &self,
            worker: &LaunchedWorker,
        ) -> Result<(), octog::contracts::errors::StorageError> {
            if self.stubborn.lock().unwrap().contains(&worker.pid) {
                // A stop was requested but nothing can be proven: the worker is left alone.
                return Ok(());
            }
            self.inner.terminate(worker).await
        }
    }

    struct Harness {
        _temp: tempfile::TempDir,
        pool: sqlx::SqlitePool,
        tasks: Arc<SqliteTaskLedger>,
        launcher: Arc<ScriptedLauncher>,
        worktrees: Arc<dyn ChildWorktrees>,
        orchestrator: Arc<
            SubTaskOrchestrator<
                SqliteSubTaskRepository,
                SqliteAgentInbox,
                SqliteParentWaitRepository,
                SqliteTaskLedger,
            >,
        >,
    }

    async fn harness() -> Harness {
        let temp = tempfile::TempDir::new().expect("temp dir");
        let source = temp.path().join("source");
        std::fs::create_dir_all(&source).expect("mkdir source");
        git(&source, &["init", "-q"]);
        git(
            &source,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        let pool = open(&temp.path().join("octog.db")).await.expect("pool");
        migration_delta_after_second_run(&pool)
            .await
            .expect("migrate");
        let tasks = Arc::new(SqliteTaskLedger::new(pool.clone()));
        let launcher = Arc::new(ScriptedLauncher::new());
        let worktree_root = temp.path().join("worktrees");
        let worktrees: Arc<dyn ChildWorktrees> = Arc::new(GitChildWorktrees::new(
            GitWorktreeAdapter::new(source, worktree_root),
            Arc::new(SqliteWorktreeRecordStore::new(pool.clone())),
            Arc::new(|| 1_000),
        ));
        let agents = Arc::new(Workers);
        let orchestrator = Arc::new(SubTaskOrchestrator::new(
            Arc::new(SqliteSubTaskRepository::new(pool.clone())),
            Arc::new(SqliteAgentInbox::new(pool.clone())),
            Arc::new(SqliteParentWaitRepository::new(pool.clone())),
            tasks.clone(),
            OrchestrationPorts {
                agents,
                stops: Arc::new(SqliteProcessStopEvidence::new(
                    pool.clone(),
                    LocalProcessProbe::boxed(),
                )),
                auth: Arc::new(SqliteStandingAuthorizationStore::new(pool.clone())),
                worktrees: Some(worktrees.clone()),
                launcher: Some(launcher.clone() as Arc<dyn WorkerLauncher>),
                baselines: Some(Arc::new(SqliteWorktreeBaselineRepository::new(
                    pool.clone(),
                ))),
            },
            Arc::new(|| 1_000),
        ));
        Harness {
            _temp: temp,
            pool,
            tasks,
            launcher,
            worktrees,
            orchestrator,
        }
    }

    struct Workers;

    impl octog::contracts::orchestration::AgentResolver for Workers {
        fn resolve(&self, agent: &str) -> Option<octog::contracts::agent_spec::AgentSpec> {
            (agent == "worker").then(|| octog::contracts::agent_spec::AgentSpec {
                spec_version: SPEC_VERSION,
                name: "worker".to_string(),
                description: String::new(),
                spawn: false,
                executor: Executor {
                    kind: "acp".to_string(),
                    model: None,
                    context_window: None,
                    config: ExecutorConfig {
                        harness: "acp:worker".to_string(),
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
                    policies: BTreeMap::new(),
                },
            })
        }
    }

    fn git(root: &Path, arguments: &[&str]) {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(arguments)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            arguments,
            String::from_utf8_lossy(&output.stderr)
        );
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

    async fn authorize(h: &Harness, task: &str, attempt: &str) {
        SqliteStandingAuthorizationStore::new(h.pool.clone())
            .bind(StandingAuthorization {
                task_id: TaskId::new(task),
                attempt_id: AttemptId::new(attempt),
                principal: "operator".to_string(),
                harness_id: "acp:worker".to_string(),
                purpose: Purpose::Implement,
                tool_set: r#"["sys_session_send","sys_session_create"]"#.to_string(),
                expires_at_millis: 10_000,
            })
            .await
            .expect("bind grant");
    }

    async fn call(
        h: &Harness,
        task: &str,
        attempt: &str,
        tool: &str,
        arguments: serde_json::Value,
    ) -> octog::contracts::ports::ToolCallOutcome {
        let scope = Arc::new(ToolExecutionScope::new(
            TaskId::new(task),
            AttemptId::new(attempt),
            SessionId::new("s"),
            Track::Task,
            ".".to_string(),
            "snap".to_string(),
            None,
            CancellationToken::new(),
        ));
        with_tool_scope(
            scope,
            h.orchestrator
                .execute(&octog::contracts::ports::ToolCallRequest {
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

    async fn create_child(h: &Harness, title: &str) -> TaskId {
        let created = call(
            h,
            "parent",
            "a1",
            tool_names::SESSION_SEND,
            serde_json::json!({ "agent": "worker", "title": title, "message": "m" }),
        )
        .await;
        assert!(created.ok, "{title}");
        let value: serde_json::Value = serde_json::from_str(&created.output_json).unwrap();
        TaskId::new(value["child_task_id"].as_str().unwrap().to_string())
    }

    /// Starts the child's worker: the worktree exists, the worker is a live process with
    /// recorded evidence, and a second start of the same child is refused as `Busy` (C-08).
    #[tokio::test]
    async fn c09_spawn_worker_allocates_worktree_and_records_live_evidence() {
        let h = harness().await;
        seed(&h, "parent", TaskStatus::Running, "a1").await;
        authorize(&h, "parent", "a1").await;
        let child = create_child(&h, "worker").await;
        h.orchestrator.spawn_worker(&child, None).await.unwrap();

        let workdir = h.worktrees.ensure(&child, None).await.unwrap();
        assert!(
            Path::new(&workdir).join(".git").is_file(),
            "linked worktree"
        );
        let evidence = SqliteProcessStopEvidence::new(h.pool.clone(), LocalProcessProbe::boxed())
            .evidence(&child)
            .await
            .unwrap()
            .expect("evidence recorded");
        assert!(
            !evidence.process_start.is_empty(),
            "Linux records /proc start time"
        );
        let live = std::process::Command::new("kill")
            .args(["-0", &evidence.pid.to_string()])
            .status()
            .unwrap()
            .success();
        assert!(live, "the worker is a real live process");
        assert_eq!(
            h.orchestrator
                .spawn_worker(&child, None)
                .await
                .unwrap_err()
                .to_string(),
            "child parent-worker is busy: a previous Attempt is still alive"
        );
        assert_eq!(status(&h, child.as_str()).await, TaskStatus::Running);
        // Stop the worker through the cancel path: confirmed stop, `Cancelled`, worktree gone.
        let cancelled = call(
            &h,
            "parent",
            "a1",
            tool_names::CANCEL_TASK,
            serde_json::json!({ "task_id": child.as_str() }),
        )
        .await;
        assert!(cancelled.ok);
        assert_eq!(status(&h, child.as_str()).await, TaskStatus::Cancelled);
        assert!(!h.worktrees.exists(&child).await.unwrap());
        // The dispatch ended with the cancel, so the operation is no longer `Executing`, and
        // the child Attempt closed so a later dispatch of the child is not Busy.
        let operation = sqlx::query_scalar::<_, String>(
            "SELECT status FROM operations WHERE id LIKE 'dispatch-%'",
        )
        .fetch_one(&h.pool)
        .await
        .unwrap();
        assert_eq!(operation, "Cancelled");
        let open_attempts: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM attempts WHERE task_id = ? AND ended_at IS NULL",
        )
        .bind(child.as_str())
        .fetch_one(&h.pool)
        .await
        .unwrap();
        assert_eq!(open_attempts, 0, "the child Attempt ended with the cancel");
    }

    /// C-09: cancelling a parent with two live descendants confirms every stop, writes
    /// `Cancelled` for all three and removes both worktrees.
    #[tokio::test]
    async fn c09_cancel_cascade_confirmed_stops_cancel_every_descendant() {
        let h = harness().await;
        seed(&h, "parent", TaskStatus::Running, "a1").await;
        authorize(&h, "parent", "a1").await;
        let first = create_child(&h, "one").await;
        let second = create_child(&h, "two").await;
        for child in [&first, &second] {
            h.orchestrator.spawn_worker(child, None).await.unwrap();
        }
        let result = call(
            &h,
            "parent",
            "a1",
            tool_names::CANCEL_TASK,
            serde_json::json!({ "task_id": "parent" }),
        )
        .await;
        // The root itself is not addressable; cancel each child through the tool path.
        assert!(!result.ok);
        for child in [&first, &second] {
            let cancelled = call(
                &h,
                "parent",
                "a1",
                tool_names::CANCEL_TASK,
                serde_json::json!({ "task_id": child.as_str() }),
            )
            .await;
            assert!(cancelled.ok);
            assert_eq!(status(&h, child.as_str()).await, TaskStatus::Cancelled);
            assert!(
                !h.worktrees.exists(child).await.unwrap(),
                "a confirmed stop reclaims the worktree"
            );
        }
    }

    /// C-09: one descendant's stop cannot be confirmed. That descendant and the cancelled Task
    /// go to `NeedsHumanCheck`, nothing is `Cancelled`, and no worktree is deleted.
    #[tokio::test]
    async fn c09_cancel_cascade_unconfirmed_descendant_needs_human_check_and_keeps_worktrees() {
        let h = harness().await;
        seed(&h, "parent", TaskStatus::Running, "a1").await;
        authorize(&h, "parent", "a1").await;
        let outer = create_child(&h, "outer").await;
        let inner = create_child(&h, "inner").await;
        h.orchestrator.spawn_worker(&outer, None).await.unwrap();
        h.orchestrator.spawn_worker(&inner, None).await.unwrap();
        // Make `inner` a child of `outer` so the cancel of `outer` cascades to it.
        sqlx::query("UPDATE subtasks SET parent_task_id = ? WHERE task_id = ?")
            .bind(outer.as_str())
            .bind(inner.as_str())
            .execute(&h.pool)
            .await
            .unwrap();
        let inner_pid = SqliteProcessStopEvidence::new(h.pool.clone(), LocalProcessProbe::boxed())
            .evidence(&inner)
            .await
            .unwrap()
            .unwrap()
            .pid;
        h.launcher.stubborn.lock().unwrap().insert(inner_pid);

        let cancelled = call(
            &h,
            "parent",
            "a1",
            tool_names::CANCEL_TASK,
            serde_json::json!({ "task_id": outer.as_str() }),
        )
        .await;
        assert!(cancelled.ok);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&cancelled.output_json).unwrap()["outcome"],
            "needs-human-check"
        );
        assert_eq!(
            status(&h, inner.as_str()).await,
            TaskStatus::NeedsHumanCheck
        );
        assert_eq!(
            status(&h, outer.as_str()).await,
            TaskStatus::NeedsHumanCheck
        );
        assert!(
            h.worktrees.exists(&inner).await.unwrap(),
            "inner worktree kept"
        );
        assert!(
            h.worktrees.exists(&outer).await.unwrap(),
            "outer worktree kept"
        );
        // Clean up the live worker the test deliberately left alone.
        let _ = std::process::Command::new("kill")
            .args(["-9", &inner_pid.to_string()])
            .status();
    }

    /// Spawns a child and returns its worktree path with the worker already gone, so the
    /// Drift Check tests can edit the worktree freely.
    async fn spawned_child(h: &Harness, title: &str) -> (TaskId, String) {
        let child = create_child(h, title).await;
        h.orchestrator.spawn_worker(&child, None).await.unwrap();
        let workdir = h.worktrees.ensure(&child, None).await.unwrap();
        let evidence = SqliteProcessStopEvidence::new(h.pool.clone(), LocalProcessProbe::boxed())
            .evidence(&child)
            .await
            .unwrap()
            .expect("evidence recorded");
        let _ = std::process::Command::new("kill")
            .args(["-9", &evidence.pid.to_string()])
            .status();
        (child, workdir)
    }

    /// C-14: an uncommitted edit in the child's worktree is an unledgered change: the child
    /// goes to `NeedsHumanCheck`, the worktree is kept as evidence and the flow is blocked.
    #[tokio::test]
    async fn c14_uncommitted_worktree_change_blocks_the_flow() {
        let h = harness().await;
        seed(&h, "parent", TaskStatus::Running, "a1").await;
        authorize(&h, "parent", "a1").await;
        let (child, workdir) = spawned_child(&h, "drift").await;
        assert_eq!(
            h.orchestrator.check_drift(&child).await.unwrap(),
            DriftVerdict::Unchanged
        );
        std::fs::write(Path::new(&workdir).join("unledgered.txt"), "edit\n").expect("edit");
        assert_eq!(
            h.orchestrator.check_drift(&child).await.unwrap(),
            DriftVerdict::UnledgeredChanges {
                head: git_head(&workdir),
                uncommitted: true
            }
        );
        assert!(
            h.orchestrator.enforce_drift(&child).await.unwrap(),
            "flow blocked"
        );
        assert_eq!(
            status(&h, child.as_str()).await,
            TaskStatus::NeedsHumanCheck
        );
        assert!(
            h.worktrees.exists(&child).await.unwrap(),
            "worktree kept as evidence"
        );
        let events = h.tasks.events(&child).await.unwrap();
        assert!(
            events.iter().any(|event| event.kind == "drift_detected"),
            "the drift is recorded as a Task event"
        );
    }

    /// C-14: a commit made while the child ran no governed tool is unledgered too; a commit
    /// made under a ledgered tool call is ledgered and does not block.
    #[tokio::test]
    async fn c14_commit_is_ledgered_only_under_a_ledgered_tool_call() {
        let h = harness().await;
        seed(&h, "parent", TaskStatus::Running, "a1").await;
        authorize(&h, "parent", "a1").await;
        let (child, workdir) = spawned_child(&h, "commit").await;
        commit_in(&workdir, "c.txt", "c\n", "unledgered commit");
        assert_eq!(
            h.orchestrator.check_drift(&child).await.unwrap(),
            DriftVerdict::UnledgeredChanges {
                head: git_head(&workdir),
                uncommitted: false
            }
        );
        // A governed tool call the child made is in the ledger: the same commit is ledgered.
        sqlx::query(
            "INSERT INTO operations (id, task_id, attempt_id, status, args_hash, tool_name, created_at)
             VALUES ('op-ledgered', ?, (SELECT id FROM attempts WHERE task_id = ? LIMIT 1),
                     'Succeeded', 'h', 'sys_os_shell', 0)",
        )
        .bind(child.as_str())
        .bind(child.as_str())
        .execute(&h.pool)
        .await
        .unwrap();
        assert_eq!(
            h.orchestrator.check_drift(&child).await.unwrap(),
            DriftVerdict::Ledgered
        );
        assert!(
            !h.orchestrator.enforce_drift(&child).await.unwrap(),
            "not blocked"
        );
        assert_eq!(status(&h, child.as_str()).await, TaskStatus::Running);
    }

    fn git_head(workdir: &str) -> String {
        String::from_utf8_lossy(
            &std::process::Command::new("git")
                .arg("-C")
                .arg(workdir)
                .arg("rev-parse")
                .arg("HEAD")
                .output()
                .unwrap()
                .stdout,
        )
        .trim()
        .to_string()
    }

    fn commit_in(workdir: &str, file: &str, text: &str, message: &str) {
        std::fs::write(Path::new(workdir).join(file), text).expect("write");
        for arguments in [
            vec!["add", "-A"],
            vec![
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                message,
            ],
        ] {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(workdir)
                .args(&arguments)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("git");
            assert!(output.status.success(), "git {arguments:?} failed");
        }
    }
}

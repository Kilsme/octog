// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 4 ledger, outbox and crash-recovery acceptance tests (spec §11, §12, §17.4-§17.5).
//!
//! Crash injection is deterministic: tests seed the exact ledger state each failure point would
//! leave behind (uncommitted states are represented by their committed predecessor) and then run
//! the real reconciliation or fused transaction. No sleep-based races are used.

use octog::adapters::storage::sqlite::ledger::{
    SqliteOperationLedger, SqliteOutbox, SqliteStartupReconciliation, SqliteTaskLedger,
};
use octog::adapters::storage::sqlite::{migration_delta_after_second_run, open};
use octog::contracts::errors::StorageError;
use octog::contracts::models::{AttemptId, OperationId, TaskId};
use octog::contracts::ports::{
    OperationCompletion, OperationExecutionRequest, OperationOutcome, OperationRecord,
    OperationRepository, OutboxMessage, OutboxRepository, StartupReconciliation, TaskRepository,
    TaskTransition,
};
use tempfile::TempDir;

fn grant_yaml(purpose: &str) -> String {
    format!(
        "agent_defaults:\n  standing_authorization_purpose: '{purpose}'\n  standing_authorization_tools: [sys_read_inbox]\n  standing_authorization_ttl_secs: 60\n"
    )
}

fn invalid_grants() -> [String; 5] {
    [
        grant_yaml("PRIVATE_PURPOSE"),
        grant_yaml(""),
        "agent_defaults:\n  standing_authorization_purpose:\n".into(),
        "agent_defaults:\n  standing_authorization_purpose: null\n".into(),
        "agent_defaults:\n  standing_authorization_purpose: ~\n  standing_authorization_tools: null\n  standing_authorization_ttl_secs:\n".into(),
    ]
}

fn start_with_grant(dir: &std::path::Path, yaml: &str, expected: i32) {
    let settings = dir.join("settings.yaml");
    std::fs::write(&settings, yaml).unwrap();
    // A valid configuration reaches bind after reconciliation and exits with 4. Holding
    // the port also prevents a broken validation path from starting a long-lived service.
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_octog"));
    command.current_dir(dir).env_clear();
    #[cfg(windows)]
    command.env("SystemRoot", std::env::var_os("SystemRoot").unwrap());
    let output = command
        .env("OCTOG_HOME", dir.join("home"))
        .env("OCTOG_DATA_DIR", dir)
        .env("OCTOG_SIGNAL_SOURCES_FILE", settings)
        .env("OCTOG_SERVICE_BIND", held.local_addr().unwrap().to_string())
        .output()
        .expect("run octog");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(expected), "{stderr}");
    if expected == 2 {
        assert!(
            stderr.contains("standing_authorization_purpose"),
            "{stderr}"
        );
        assert!(!stderr.contains("panicked"), "{stderr}");
        assert!(!stderr.contains("PRIVATE_PURPOSE"));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("PRIVATE_PURPOSE"));
    }
}

async fn pool() -> (sqlx::SqlitePool, TempDir) {
    let temp = TempDir::new().expect("temporary directory");
    let pool = open(&temp.path().join("octog.db"))
        .await
        .expect("open database");
    migration_delta_after_second_run(&pool)
        .await
        .expect("run migrations twice");
    (pool, temp)
}

async fn seed_task(pool: &sqlx::SqlitePool, id: &str, status: &str) {
    sqlx::query("INSERT OR IGNORE INTO sessions (id, created_at) VALUES ('session', 1)")
        .execute(pool)
        .await
        .expect("seed session");
    sqlx::query("INSERT INTO tasks (id, status, updated_at) VALUES (?, ?, 1)")
        .bind(id)
        .bind(status)
        .execute(pool)
        .await
        .expect("seed task");
}

/// Seeds the granted approval a fused transaction validates; it issues no ticket row.
async fn seed_granted_approval(pool: &sqlx::SqlitePool, task: &str) {
    sqlx::query(
        "INSERT INTO attempts (id, task_id, session_id, reason, started_at) \
         VALUES ('attempt', ?, 'session', 'initial', 1)",
    )
    .bind(task)
    .execute(pool)
    .await
    .expect("seed attempt");
    sqlx::query("INSERT INTO approvals (id, task_id, attempt_id, status, worktree_head, snapshot_hash, created_at) VALUES ('approval', ?, 'attempt', 'approved', 'head', 'snapshot', 1)")
        .bind(task)
        .execute(pool)
        .await
        .expect("seed approval");
}

fn operation(task: &str) -> OperationRecord {
    OperationRecord {
        operation_id: OperationId::new("operation"),
        task_id: TaskId::new(task),
        attempt_id: AttemptId::new("attempt"),
        tool_name: "tool".to_string(),
        args_hash: "args".to_string(),
        status: "Pending".to_string(),
        result_json: None,
        created_at_millis: 2,
        claimed_at_millis: None,
        completed_at_millis: None,
    }
}

#[tokio::test]
async fn attempt_bindings_are_persisted_and_enforced_for_operations() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "task", "running").await;
    seed_granted_approval(&pool, "task").await;
    let operations = SqliteOperationLedger::new(pool.clone());
    operations
        .begin_execution(execution_request("task", "ticket"))
        .await
        .expect("commit with the bound attempt");
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT a.id FROM operations o JOIN attempts a ON a.id = o.attempt_id WHERE o.id = 'operation'"
        )
        .fetch_one(&pool)
        .await
        .expect("operation attempt"),
        "attempt"
    );

    let mut mismatched = execution_request("task", "ticket");
    mismatched.operation.operation_id = OperationId::new("other");
    mismatched.operation.attempt_id = AttemptId::new("other");
    let rejected = operations
        .begin_execution(mismatched)
        .await
        .expect_err("the approval was already consumed by the first execution");
    assert!(matches!(
        rejected,
        StorageError::Conflict { ref resource } if resource.contains("already consumed")
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM operations WHERE id = 'other'")
            .fetch_one(&pool)
            .await
            .expect("operation count"),
        0
    );
}

fn execution_request(task: &str, ticket_id: &str) -> OperationExecutionRequest {
    OperationExecutionRequest {
        operation: operation(task),
        idempotency_key: Some("idem".to_string()),
        ticket_id: ticket_id.to_string(),
        approval_id: octog::contracts::models::ApprovalId::new("approval"),
        session_id: "session".to_string(),
        workdir: "workdir".to_string(),
        snapshot_hash: "snapshot".to_string(),
        allow_network: false,
        event_kind: "OperationExecuting".to_string(),
        event_payload: "{}".to_string(),
        outbox_event_id: Some("operation-outbox".to_string()),
        outbox_topic: Some("operations".to_string()),
        timestamp_millis: 2,
    }
}

async fn task_status(pool: &sqlx::SqlitePool, task: &str) -> String {
    sqlx::query_scalar::<_, String>("SELECT status FROM tasks WHERE id = ?")
        .bind(task)
        .fetch_one(pool)
        .await
        .expect("task status")
}

async fn operation_status(pool: &sqlx::SqlitePool, operation: &str) -> String {
    sqlx::query_scalar::<_, String>("SELECT status FROM operations WHERE id = ?")
        .bind(operation)
        .fetch_one(pool)
        .await
        .expect("operation status")
}

#[tokio::test]
async fn a01_task_state_event_and_outbox_commit_or_rollback_together() {
    let (pool, _temp) = pool().await;
    let ledger = SqliteTaskLedger::new(pool.clone());
    let task = TaskId::new("task");
    seed_task(&pool, task.as_str(), "queued").await;
    ledger
        .commit_transition(TaskTransition {
            task_id: task.clone(),
            from: octog::contracts::models::TaskStatus::Queued,
            to: octog::contracts::models::TaskStatus::Running,
            event_kind: "TaskRunning".to_string(),
            event_payload: "{}".to_string(),
            outbox_event_id: "event".to_string(),
            outbox_topic: "tasks".to_string(),
            timestamp_millis: 2,
        })
        .await
        .expect("commit");
    assert_eq!(task_status(&pool, task.as_str()).await, "running");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM task_events")
            .fetch_one(&pool)
            .await
            .expect("events"),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM outbox")
            .fetch_one(&pool)
            .await
            .expect("outbox"),
        1
    );
    let conflict = ledger
        .commit_transition(TaskTransition {
            task_id: task.clone(),
            from: octog::contracts::models::TaskStatus::Queued,
            to: octog::contracts::models::TaskStatus::Running,
            event_kind: "TaskRunning".to_string(),
            event_payload: "{}".to_string(),
            outbox_event_id: "event-2".to_string(),
            outbox_topic: "tasks".to_string(),
            timestamp_millis: 3,
        })
        .await
        .expect_err("illegal transition");
    assert!(
        matches!(
            conflict,
            StorageError::Conflict { .. } | StorageError::PreconditionFailed { .. }
        ),
        "unexpected error: {conflict:?}"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM outbox")
            .fetch_one(&pool)
            .await
            .expect("outbox after rollback"),
        1
    );
}

#[tokio::test]
async fn a02_splitting_the_transition_exposes_a_bad_intermediate_state() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "task", "queued").await;
    sqlx::query("UPDATE tasks SET status = 'running'")
        .execute(&pool)
        .await
        .expect("simulate a status-only intermediate write");
    let events = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM task_events")
        .fetch_one(&pool)
        .await
        .expect("events");
    let outbox = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM outbox")
        .fetch_one(&pool)
        .await
        .expect("outbox");
    assert_eq!(
        (events, outbox),
        (0, 0),
        "a split implementation would leave status without its ledger records"
    );
    assert_eq!(task_status(&pool, "task").await, "running");
}

#[tokio::test]
async fn a05_duplicate_idempotency_and_outbox_delivery_are_safe() {
    let (pool, _temp) = pool().await;
    let operations = SqliteOperationLedger::new(pool.clone());
    let outbox = SqliteOutbox::new(pool.clone());
    seed_task(&pool, "task", "running").await;
    sqlx::query(
        "INSERT INTO attempts (id, task_id, session_id, reason, started_at) \
         VALUES ('attempt', 'task', 'session', 'initial', 1)",
    )
    .execute(&pool)
    .await
    .expect("seed attempt");
    operations
        .create(operation("task"), "idem".to_string())
        .await
        .expect("create");
    let duplicate = operations
        .create(operation("task"), "idem".to_string())
        .await
        .expect_err("duplicate idempotency key");
    assert!(matches!(duplicate, StorageError::Conflict { .. }));
    outbox
        .append(OutboxMessage {
            event_id: "event".to_string(),
            topic: "tasks".to_string(),
            payload: "{}".to_string(),
            created_at_millis: 1,
        })
        .await
        .expect("append");
    assert_eq!(outbox.pending().await.expect("pending").len(), 1);
    outbox
        .mark_published("event", 2)
        .await
        .expect("mark published");
    assert!(outbox.pending().await.expect("pending").is_empty());
}

#[tokio::test]
async fn a07_executing_operations_reconcile_to_unknown_and_suspend_the_task() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "task", "running").await;
    seed_granted_approval(&pool, "task").await;
    let operations = SqliteOperationLedger::new(pool.clone());
    operations
        .begin_execution(execution_request("task", "ticket"))
        .await
        .expect("commit fused pre-call transaction");
    let reconciliation = SqliteStartupReconciliation::new(pool.clone());
    let report = reconciliation
        .startup_reconciliation()
        .await
        .expect("reconcile");
    assert_eq!(report.operations_unknown, 1);
    assert_eq!(report.tasks_suspended, 1);
    assert_eq!(operation_status(&pool, "operation").await, "Unknown");
    assert_eq!(task_status(&pool, "task").await, "needs_human_check");
    let ticket_rows =
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM sandbox_tickets WHERE id = 'ticket'")
            .fetch_one(&pool)
            .await
            .expect("ticket count");
    assert!(
        ticket_rows == 0,
        "cleanup removes the approval-bound ticket; it cannot be replayed"
    );
    let second = reconciliation
        .startup_reconciliation()
        .await
        .expect("second run");
    assert_eq!(second.operations_unknown, 0);
    assert_eq!(second.tasks_suspended, 0);
}

#[test]
fn invalid_grant_purpose_creates_no_database() {
    for yaml in invalid_grants() {
        let dir = TempDir::new().unwrap();
        start_with_grant(dir.path(), &yaml, 2);
        assert!(!dir.path().join("octog.db").exists());
    }
}

#[tokio::test]
async fn invalid_grant_purpose_preserves_the_ledger_until_corrected() {
    let (pool, dir) = pool().await;
    seed_task(&pool, "task", "running").await;
    seed_granted_approval(&pool, "task").await;
    SqliteOperationLedger::new(pool.clone())
        .begin_execution(execution_request("task", "ticket"))
        .await
        .expect("commit the interrupted operation");

    // Compare on one connection so any other connection's commit, including cleanup of
    // the approval, ticket, event or Outbox row, would change the observed data version.
    let mut observer = pool.acquire().await.unwrap();
    let version = sqlx::query_scalar::<_, i64>("PRAGMA data_version")
        .fetch_one(&mut *observer)
        .await
        .unwrap();
    for yaml in invalid_grants() {
        start_with_grant(dir.path(), &yaml, 2);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("PRAGMA data_version")
                .fetch_one(&mut *observer)
                .await
                .unwrap(),
            version
        );
        assert_eq!(task_status(&pool, "task").await, "running");
        assert_eq!(operation_status(&pool, "operation").await, "Executing");
    }
    for _ in 0..2 {
        start_with_grant(dir.path(), &grant_yaml("review"), 4);
        assert_eq!(task_status(&pool, "task").await, "needs_human_check");
        assert_eq!(operation_status(&pool, "operation").await, "Unknown");
        let counts = sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT (SELECT COUNT(*) FROM operations),
                    (SELECT COUNT(*) FROM task_events WHERE kind = 'reconciled'),
                    (SELECT COUNT(*) FROM outbox WHERE topic = 'task.lifecycle')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(counts, (1, 1, 1), "no replay or duplicate recovery");
    }
}

#[tokio::test]
async fn a08_running_without_uncertain_effects_requeues_the_task() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "task", "running").await;
    let reconciliation = SqliteStartupReconciliation::new(pool.clone());
    reconciliation
        .startup_reconciliation()
        .await
        .expect("reconcile");
    assert_eq!(task_status(&pool, "task").await, "queued");
}

#[tokio::test]
async fn a09_waiting_approval_suspends_instead_of_replaying() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "task", "waiting_approval").await;
    let reconciliation = SqliteStartupReconciliation::new(pool.clone());
    reconciliation
        .startup_reconciliation()
        .await
        .expect("reconcile");
    assert_eq!(task_status(&pool, "task").await, "needs_human_check");
}

#[tokio::test]
async fn a10_reconciliation_cleans_orphans_and_stays_idempotent() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "task", "running").await;
    seed_task(&pool, "done", "completed").await;
    sqlx::query(
        "INSERT INTO resource_locks (key, owner_task_id, owner_attempt_id, expires_at) VALUES
         ('expired', 'done', 'attempt-done', 9000), ('boundary', 'task', 'attempt', 10000),
         ('missing', 'gone', 'attempt-gone', 130000), ('requeued', 'task', 'attempt', 130000)",
    )
    .execute(&pool)
    .await
    .expect("seed expired and orphaned locks");
    let outbox = SqliteOutbox::new(pool.clone());
    outbox
        .append(OutboxMessage {
            event_id: "pending".to_string(),
            topic: "tasks".to_string(),
            payload: "{}".to_string(),
            created_at_millis: 1,
        })
        .await
        .expect("append");
    let reconciliation = SqliteStartupReconciliation::new(pool.clone());
    let first = reconciliation
        .startup_reconciliation_at(10000)
        .await
        .expect("first run");
    assert_eq!(first.pending_outbox, 2, "existing message plus recovery");
    assert_eq!(first.expired_locks_removed, 2);
    assert_eq!(first.orphan_locks_removed, 2);
    let locks = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM resource_locks")
        .fetch_one(&pool)
        .await
        .expect("locks");
    assert_eq!(locks, 0);
    let second = reconciliation
        .startup_reconciliation_at(10000)
        .await
        .expect("second run");
    assert_eq!(second.expired_locks_removed, 0);
    assert_eq!(second.orphan_locks_removed, 0);
    assert_eq!(second.pending_outbox, first.pending_outbox);
}

#[tokio::test]
async fn a11_crash_points_one_two_three_four_and_nine_recover_deterministically() {
    let (pool, _temp) = pool().await;
    let reconciliation = SqliteStartupReconciliation::new(pool.clone());

    seed_task(&pool, "crash-before", "queued").await;
    reconciliation
        .startup_reconciliation()
        .await
        .expect("point 1 leaves the previous committed state");
    assert_eq!(task_status(&pool, "crash-before").await, "queued");

    seed_task(&pool, "crash-after-commit", "running").await;
    let outbox = SqliteOutbox::new(pool.clone());
    outbox
        .append(OutboxMessage {
            event_id: "committed".to_string(),
            topic: "tasks".to_string(),
            payload: "{}".to_string(),
            created_at_millis: 1,
        })
        .await
        .expect("committed outbox record");
    reconciliation
        .startup_reconciliation()
        .await
        .expect("point 2");
    assert_eq!(task_status(&pool, "crash-after-commit").await, "queued");
    let pending = outbox.pending().await.expect("pending");
    assert_eq!(pending.len(), 2);
    assert!(pending.iter().any(|row| row.event_id == "committed"));
    assert!(pending.iter().any(|row| row.topic == "task.lifecycle"
        && row.event_id == "task-reconciled-crash-after-commit-1"));

    seed_task(&pool, "crash-executing", "running").await;
    sqlx::query("INSERT INTO attempts (id, task_id, session_id, reason, started_at) VALUES ('attempt-executing', 'crash-executing', 'session', 'initial', 1)").execute(&pool).await.expect("seed attempt");
    sqlx::query("INSERT INTO operations (id, task_id, attempt_id, status, args_hash, tool_name, created_at) VALUES ('executing', 'crash-executing', 'attempt-executing', 'Executing', 'args', 'tool', 1)")
        .execute(&pool)
        .await
        .expect("seed point 3");
    reconciliation
        .startup_reconciliation()
        .await
        .expect("point 3");
    assert_eq!(operation_status(&pool, "executing").await, "Unknown");

    seed_task(&pool, "crash-result", "running").await;
    sqlx::query("INSERT INTO attempts (id, task_id, session_id, reason, started_at) VALUES ('attempt-result', 'crash-result', 'session', 'initial', 1)").execute(&pool).await.expect("seed attempt");
    sqlx::query("INSERT INTO operations (id, task_id, attempt_id, status, args_hash, tool_name, created_at) VALUES ('result', 'crash-result', 'attempt-result', 'Executing', 'args', 'tool', 1)")
        .execute(&pool)
        .await
        .expect("seed point 4/9");
    reconciliation
        .startup_reconciliation()
        .await
        .expect("point 9");
    assert_eq!(operation_status(&pool, "result").await, "Unknown");
    assert_eq!(
        task_status(&pool, "crash-result").await,
        "needs_human_check"
    );
}

#[tokio::test]
async fn a13_migrations_are_idempotent_with_existing_data() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "existing", "running").await;
    let delta = migration_delta_after_second_run(&pool)
        .await
        .expect("run migrations twice");
    assert_eq!(delta, 0);
    assert_eq!(task_status(&pool, "existing").await, "running");
}

#[tokio::test]
async fn complete_execution_records_unknown_without_replaying() {
    let (pool, _temp) = pool().await;
    let operations = SqliteOperationLedger::new(pool.clone());
    seed_task(&pool, "task", "running").await;
    seed_granted_approval(&pool, "task").await;
    operations
        .begin_execution(execution_request("task", "ticket"))
        .await
        .expect("start");
    operations
        .complete_execution(OperationCompletion {
            operation_id: OperationId::new("operation"),
            outcome: OperationOutcome::Unknown,
            result_json: None,
            event_kind: "OperationUnknown".to_string(),
            event_payload: "{}".to_string(),
            outbox_event_id: None,
            outbox_topic: None,
            timestamp_millis: 3,
        })
        .await
        .expect("complete");
    assert_eq!(operation_status(&pool, "operation").await, "Unknown");
    let reconciliation = SqliteStartupReconciliation::new(pool.clone());
    reconciliation
        .startup_reconciliation()
        .await
        .expect("reconcile");
    assert_eq!(task_status(&pool, "task").await, "needs_human_check");
}

#[tokio::test]
async fn recovery_publishes_every_real_transition_once_with_its_commit_time() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "task", "running").await;
    let recovery = SqliteStartupReconciliation::new(pool.clone());
    for (now, expected) in [(10000, 1), (20000, 2)] {
        let first = recovery.startup_reconciliation_at(now).await.unwrap();
        assert_eq!(first.tasks_requeued, 1);
        let again = recovery.startup_reconciliation_at(now + 1).await.unwrap();
        assert_eq!(again.tasks_requeued, 0);
        assert_eq!(again.pending_outbox, expected);
        let rows = sqlx::query_as::<_, (String, i64, i64, i64, String)>(
            "SELECT t.status,t.updated_at,e.created_at,o.created_at,o.payload FROM tasks t
             JOIN task_events e ON t.id=e.task_id
             JOIN outbox o ON o.payload=e.payload AND o.created_at=e.created_at
             WHERE t.id='task' AND e.kind='reconciled' AND o.topic='task.lifecycle'
             ORDER BY e.seq",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), expected);
        let (status, updated, event, outbox, payload) = rows.last().unwrap();
        assert_eq!(status, "queued");
        assert_eq!([*updated, *event, *outbox], [now as i64; 3]);
        let value: serde_json::Value = serde_json::from_str(payload).unwrap();
        assert_eq!(value["task_id"], "task");
        assert_eq!(value["to"], "queued");
        if expected == 1 {
            sqlx::query("UPDATE tasks SET status='running' WHERE id='task'")
                .execute(&pool)
                .await
                .unwrap();
        }
    }
}

#[tokio::test]
async fn recovery_outbox_failure_rolls_back_state_and_event() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "task", "running").await;
    sqlx::query(
        "CREATE TRIGGER stop_recovery BEFORE INSERT ON outbox
        BEGIN SELECT RAISE(ABORT, 'simulated write failure'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let recovery = SqliteStartupReconciliation::new(pool.clone());
    assert!(recovery.startup_reconciliation_at(10000).await.is_err());
    assert_eq!(task_status(&pool, "task").await, "running");
    let events: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM task_events")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(events, 0);
}

#[tokio::test]
async fn regression_restart_after_success_only_suspends_an_unfinished_attempt() {
    for finished in [false, true] {
        let (pool, temp) = pool().await;
        seed_task(&pool, "task", "running").await;
        seed_granted_approval(&pool, "task").await;
        let ops = SqliteOperationLedger::new(pool.clone());
        ops.begin_execution(execution_request("task", "ticket"))
            .await
            .unwrap();
        ops.complete_execution(OperationCompletion {
            operation_id: OperationId::new("operation"),
            outcome: OperationOutcome::Succeeded,
            result_json: Some("{}".into()),
            event_kind: "OperationSucceeded".into(),
            event_payload: "{}".into(),
            outbox_event_id: Some("operation-result".into()),
            outbox_topic: Some("operations".into()),
            timestamp_millis: 3,
        })
        .await
        .unwrap();
        if finished {
            sqlx::query("UPDATE attempts SET ended_at = 4 WHERE id = 'attempt'")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO attempts (id, task_id, session_id, reason, started_at)
                 VALUES ('next', 'task', 'session', 'retry', 5)",
            )
            .execute(&pool)
            .await
            .unwrap();
        }
        pool.close().await;
        // The occupied port stops the real service immediately after startup reconciliation.
        for _ in 0..2 {
            start_with_grant(temp.path(), "{}", 4);
            let db = open(&temp.path().join("octog.db")).await.unwrap();
            assert_eq!(operation_status(&db, "operation").await, "Succeeded");
            let expected = if finished {
                "queued"
            } else {
                "needs_human_check"
            };
            assert_eq!(task_status(&db, "task").await, expected);
            let published: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM task_events e JOIN outbox o ON o.payload=e.payload
                 WHERE e.task_id='task' AND e.kind='reconciled' AND o.topic='task.lifecycle'",
            )
            .fetch_one(&db)
            .await
            .unwrap();
            assert_eq!(published, 1);
            db.close().await;
        }
    }
}

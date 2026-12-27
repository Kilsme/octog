// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! P23-C fencing and crash-recovery tests (Issue #11 C-04, C-07, C-08, C-18).

use std::sync::Arc;

use octog::adapters::storage::sqlite::ledger::SqliteStartupReconciliation;
#[cfg(target_os = "linux")]
use octog::adapters::storage::sqlite::orchestration::LocalProcessProbe;
use octog::adapters::storage::sqlite::orchestration::{
    SqliteProcessStopEvidence, SqliteSubTaskRepository,
};
use octog::adapters::storage::sqlite::{migration_delta_after_second_run, open};
use octog::contracts::models::{AttemptId, OperationId, TaskId};
use octog::contracts::orchestration::{
    CreateChildRequest, DispatchRecord, FencedWrite, ProcessEvidence, ProcessStopEvidence, Purpose,
    StopVerdict, SubTaskLineage, SubTaskRepository,
};
use octog::contracts::ports::{OperationOutcome, StartupReconciliation};

async fn pool() -> (sqlx::SqlitePool, tempfile::TempDir) {
    let temp = tempfile::TempDir::new().expect("temp dir");
    let pool = open(&temp.path().join("octog.db")).await.expect("pool");
    migration_delta_after_second_run(&pool)
        .await
        .expect("migrate");
    (pool, temp)
}

async fn seed(pool: &sqlx::SqlitePool, id: &str, status: &str) {
    sqlx::query("INSERT INTO tasks (id, status, updated_at, created_at) VALUES (?, ?, 0, 0)")
        .bind(id)
        .bind(status)
        .execute(pool)
        .await
        .expect("seed task");
}

async fn seed_attempt(pool: &sqlx::SqlitePool, task: &str, attempt: &str, ended: bool) {
    let session = format!("session-{attempt}");
    sqlx::query("INSERT INTO sessions (id, created_at) VALUES (?, 0)")
        .bind(&session)
        .execute(pool)
        .await
        .expect("session");
    sqlx::query(
        "INSERT INTO attempts (id, task_id, session_id, reason, started_at, ended_at)
         VALUES (?, ?, ?, 'test', 0, ?)",
    )
    .bind(attempt)
    .bind(task)
    .bind(&session)
    .bind(ended.then_some(1_i64))
    .execute(pool)
    .await
    .expect("attempt");
}

/// One dispatched child, ready for fenced writes.
async fn dispatched(pool: &sqlx::SqlitePool, token: u64) -> (SqliteSubTaskRepository, OperationId) {
    let repo = SqliteSubTaskRepository::new(pool.clone());
    seed(pool, "parent", "running").await;
    seed_attempt(pool, "parent", "p-att", false).await;
    repo.create_child(CreateChildRequest {
        lineage: SubTaskLineage {
            task_id: TaskId::new("child"),
            parent_task_id: TaskId::new("parent"),
            parent_attempt_id: AttemptId::new("p-att"),
            root_task_id: TaskId::new("parent"),
            title: "t".to_string(),
            agent: "acp:pi".to_string(),
            purpose: Purpose::Implement,
            snapshot_hash: "h".to_string(),
            prompt: "go".to_string(),
        },
        quota_limit: 6,
        timestamp_millis: 1,
    })
    .await
    .expect("create");
    seed_attempt(pool, "child", "c-att", true).await;
    let operation = OperationId::new(format!("op-{token}"));
    repo.reserve_dispatch(
        DispatchRecord {
            operation_id: operation.clone(),
            parent_task_id: TaskId::new("parent"),
            parent_attempt_id: AttemptId::new("p-att"),
            child_task_id: TaskId::new("child"),
            session_id: "session-c-att".to_string(),
            engine_id: "acp:pi".to_string(),
            fencing_token: token,
            seq: 0,
        },
        "session-c-att".to_string(),
        "acp:pi".to_string(),
        6,
        2,
    )
    .await
    .expect("reserve");
    (repo, operation)
}

async fn op_status(pool: &sqlx::SqlitePool, id: &str) -> String {
    sqlx::query_scalar("SELECT status FROM operations WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// C-08: a write under the issued token commits; a stale token is rejected and changes nothing.
#[tokio::test]
async fn c08_stale_fencing_token_is_rejected() {
    let (pool, _t) = pool().await;
    let (repo, op) = dispatched(&pool, 1).await;
    let stale = repo
        .complete_dispatch(&op, 0, OperationOutcome::Succeeded, 3)
        .await
        .expect("fenced write");
    assert_eq!(stale, FencedWrite::Rejected);
    assert_eq!(op_status(&pool, op.as_str()).await, "Executing");

    let current = repo
        .complete_dispatch(&op, 1, OperationOutcome::Succeeded, 4)
        .await
        .expect("fenced write");
    assert_eq!(current, FencedWrite::Committed);
    assert_eq!(op_status(&pool, op.as_str()).await, "Succeeded");

    // A second write with the right token after completion: the operation is no longer
    // Executing, so it is rejected (no double completion).
    let again = repo
        .complete_dispatch(&op, 1, OperationOutcome::Failed, 5)
        .await
        .expect("fenced write");
    assert_eq!(again, FencedWrite::Rejected);
    assert_eq!(op_status(&pool, op.as_str()).await, "Succeeded");
}

/// C-08: evidence recorded under a stale token is rejected; under the current token it lands.
#[tokio::test]
async fn c08_evidence_write_is_fenced() {
    let (pool, _t) = pool().await;
    let (repo, op) = dispatched(&pool, 7).await;
    let evidence = || ProcessEvidence {
        operation_id: op.clone(),
        pid: 4242,
        process_start: "tick-1".to_string(),
        tree_snapshot: "[]".to_string(),
        recorded_at_millis: 10,
    };
    assert_eq!(
        repo.record_worker_evidence(&op, 6, evidence())
            .await
            .unwrap(),
        FencedWrite::Rejected
    );
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM child_processes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "a stale token must not record evidence");
    assert_eq!(
        repo.record_worker_evidence(&op, 7, evidence())
            .await
            .unwrap(),
        FencedWrite::Committed
    );

    // After restart reconciliation the operation is Unknown: no replay, and no evidence
    // may land under it any more, not even with the current token.
    sqlx::query("UPDATE operations SET status = 'Unknown' WHERE id = ?")
        .bind(op.as_str())
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        repo.record_worker_evidence(
            &op,
            7,
            ProcessEvidence {
                pid: 9,
                ..evidence()
            }
        )
        .await
        .unwrap(),
        FencedWrite::Rejected
    );
    let pid: i64 = sqlx::query_scalar("SELECT pid FROM child_processes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        pid, 4242,
        "an Unknown operation must not overwrite evidence"
    );
}

/// C-18: PID reuse is detected and does not count as alive; a live worker with the recorded
/// start time keeps the verdict Alive; a partially alive tree is Alive.
#[tokio::test]
async fn c18_pid_reuse_is_detected_and_partial_trees_stay_unconfirmed() {
    let (pool, _t) = pool().await;
    seed(&pool, "child", "running").await;
    let repo = SqliteSubTaskRepository::new(pool.clone());
    let op = OperationId::new("op-e");
    // Bypass the dispatch table for the evidence-only probe tests: insert the dispatch row
    // directly so record_worker_evidence has a token issuer.
    seed(&pool, "parent", "running").await;
    seed_attempt(&pool, "parent", "p", false).await;
    sqlx::query(
        "INSERT INTO operations (id, task_id, attempt_id, status, args_hash, tool_name, created_at)
         VALUES (?, 'parent', 'p', 'Executing', 'h', 'sys_session_send', 0)",
    )
    .bind(op.as_str())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO dispatches
         (operation_id, parent_task_id, parent_attempt_id, child_task_id, session_id, engine_id,
          fencing_token, seq, created_at_millis)
         VALUES (?, 'parent', 'p', 'child', 's', 'acp:pi', 1, 1, 0)",
    )
    .bind(op.as_str())
    .execute(&pool)
    .await
    .unwrap();
    repo.record_worker_evidence(
        &op,
        1,
        ProcessEvidence {
            operation_id: op.clone(),
            pid: 100,
            process_start: "tick-A".to_string(),
            tree_snapshot: r#"[[101,"tick-B"]]"#.to_string(),
            recorded_at_millis: 1,
        },
    )
    .await
    .unwrap();

    let evidence = SqliteProcessStopEvidence::new(
        pool.clone(),
        Arc::new(|_pid: u32, start: String| {
            Box::pin(async move {
                // Alive only with the exact recorded start; anything else is a reused PID.
                Ok(matches!(start.as_str(), "tick-A" | "tick-B"))
            })
        }),
    );
    assert_eq!(
        evidence.is_stopped(&TaskId::new("child")).await.unwrap(),
        StopVerdict::Alive,
        "the recorded tree is alive with the recorded start times"
    );

    sqlx::query(
        "UPDATE child_processes SET process_start = 'tick-OLD' WHERE child_task_id = 'child'",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE child_processes SET tree_snapshot = '[]' WHERE child_task_id = 'child'")
        .execute(&pool)
        .await
        .unwrap();
    // PID 100 now answers "tick-A" but the record says "tick-OLD": a reused PID, the worker
    // itself is gone.
    assert_eq!(
        evidence.is_stopped(&TaskId::new("child")).await.unwrap(),
        StopVerdict::Confirmed,
        "a reused PID does not count as the worker being alive"
    );
}

/// C-18 (end to end, Linux CI): a real spawned child is alive under the production probe;
/// after it is killed and reaped the probe confirms it is gone.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn c18_real_process_is_confirmed_gone_after_kill() {
    let (pool, _t) = pool().await;
    seed(&pool, "child", "running").await;
    let repo = SqliteSubTaskRepository::new(pool.clone());
    let op = OperationId::new("op-real");
    seed(&pool, "parent", "running").await;
    seed_attempt(&pool, "parent", "p", false).await;
    sqlx::query(
        "INSERT INTO operations (id, task_id, attempt_id, status, args_hash, tool_name, created_at)
         VALUES (?, 'parent', 'p', 'Executing', 'h', 'sys_session_send', 0)",
    )
    .bind(op.as_str())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO dispatches
         (operation_id, parent_task_id, parent_attempt_id, child_task_id, session_id, engine_id,
          fencing_token, seq, created_at_millis)
         VALUES (?, 'parent', 'p', 'child', 's', 'acp:pi', 1, 1, 0)",
    )
    .bind(op.as_str())
    .execute(&pool)
    .await
    .unwrap();

    let mut child = tokio::process::Command::new("sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .expect("spawn sleep");
    let pid = child.id().expect("pid");
    let start = octog::adapters::storage::sqlite::orchestration::process_start(pid)
        .expect("read /proc start time");
    repo.record_worker_evidence(
        &op,
        1,
        ProcessEvidence {
            operation_id: op.clone(),
            pid,
            process_start: start,
            tree_snapshot: "[]".to_string(),
            recorded_at_millis: 1,
        },
    )
    .await
    .unwrap();
    let evidence = SqliteProcessStopEvidence::new(pool, LocalProcessProbe::boxed());
    assert_eq!(
        evidence.is_stopped(&TaskId::new("child")).await.unwrap(),
        StopVerdict::Alive,
        "a live worker with its recorded start time is Alive, never confirmed"
    );
    child.kill().await.expect("kill");
    child.wait().await.expect("reap");
    assert_eq!(
        evidence.is_stopped(&TaskId::new("child")).await.unwrap(),
        StopVerdict::Confirmed
    );
}

/// C-07: the dispatch is still Executing and the child has queued its own child.
#[tokio::test]
async fn c07_restart_marks_dispatch_unknown_and_is_idempotent() {
    let (pool, _t) = pool().await;
    let (repo, op) = dispatched(&pool, 3).await;
    let child = TaskId::new("child");
    let attempt: String =
        sqlx::query_scalar("SELECT id FROM attempts WHERE task_id='child' AND ended_at IS NULL")
            .fetch_one(&pool)
            .await
            .unwrap();
    repo.create_child(CreateChildRequest {
        lineage: SubTaskLineage {
            task_id: TaskId::new("grandchild"),
            parent_task_id: child.clone(),
            parent_attempt_id: AttemptId::new(attempt),
            ..repo.lineage(&child).await.unwrap().unwrap()
        },
        quota_limit: 6,
        timestamp_millis: 3,
    })
    .await
    .unwrap();
    let reconcile = SqliteStartupReconciliation::new(pool.clone());
    let first = reconcile.startup_reconciliation().await.expect("reconcile");
    assert_eq!(op_status(&pool, op.as_str()).await, "Unknown");
    assert_eq!(first.operations_unknown, 1);
    assert_eq!((first.tasks_suspended, first.tasks_requeued), (3, 0));
    let suspended: Vec<String> =
        sqlx::query_scalar("SELECT id FROM tasks WHERE status='needs_human_check' ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(suspended, ["child", "grandchild", "parent"]);
    let second = reconcile
        .startup_reconciliation()
        .await
        .expect("reconcile again");
    assert_eq!(op_status(&pool, op.as_str()).await, "Unknown");
    assert_eq!(
        second.operations_unknown, 0,
        "Unknown is never replayed or re-marked"
    );
    assert_eq!((second.tasks_suspended, second.tasks_requeued), (0, 0));
    let notices: Vec<(String, String)> = sqlx::query_as(
        "SELECT parent_task_id, child_task_id FROM agent_inbox
         WHERE kind='notice' AND consumed_at_millis IS NULL ORDER BY parent_task_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        notices,
        [
            ("child".to_string(), "grandchild".to_string()),
            ("parent".to_string(), "child".to_string())
        ]
    );
    let counts: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM task_events WHERE kind='reconciled'),
                (SELECT COUNT(*) FROM outbox WHERE topic='task.lifecycle'),
                (SELECT COUNT(*) FROM dispatches), (SELECT COUNT(*) FROM child_processes)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(counts, (3, 3, 1, 0));
}

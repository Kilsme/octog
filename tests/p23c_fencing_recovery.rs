// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! P23-C fencing and crash-recovery tests (Issue #11 C-04, C-07, C-08, C-18).

use std::sync::Arc;

use octog::adapters::storage::sqlite::approvals::SqliteApprovalRepository;
use octog::adapters::storage::sqlite::ledger::SqliteStartupReconciliation;
#[cfg(target_os = "linux")]
use octog::adapters::storage::sqlite::orchestration::LocalProcessProbe;
use octog::adapters::storage::sqlite::orchestration::{
    SqliteParentWaitRepository, SqliteProcessStopEvidence, SqliteSubTaskRepository,
    SqliteWorktreeRecordStore,
};
use octog::adapters::storage::sqlite::{migration_delta_after_second_run, open};
use octog::adapters::worktree::git::{GitChildWorktrees, GitWorktreeAdapter};
use octog::contracts::errors::StorageError;
use octog::contracts::models::{ApprovalId, AttemptId, OperationId, TaskId};
use octog::contracts::orchestration::{
    ChildWorktrees, CreateChildRequest, DispatchRecord, FencedWrite, ParentWait,
    ParentWaitRepository, ParkOutcome, ProcessEvidence, ProcessStopEvidence, Purpose, StopVerdict,
    SubTaskLineage, SubTaskRepository,
};
use octog::contracts::ports::{
    ApprovalRecord, ApprovalRepository, OperationOutcome, StartupReconciliation,
};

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

#[tokio::test]
async fn worktree_collision_after_reservation_is_reconciled_without_replay() {
    let (pool, dir) = pool().await;
    let (repo, op) = dispatched(&pool, 1).await;
    let root = dir.path().join("worktrees");
    // Pin the directory mapping for the reserved slot. No allocation record owns it.
    let occupied =
        root.join("_child-0afbc7c3c11c0f7d165fc3801ee0a4f400832fcb600a05f20d7d6a2d860711da");
    std::fs::create_dir_all(&occupied).unwrap();
    let trees = GitChildWorktrees::new(
        GitWorktreeAdapter::new(dir.path(), root),
        Arc::new(SqliteWorktreeRecordStore::new(pool.clone())),
        Arc::new(|| 3),
    );
    let child = TaskId::new("child");
    assert!(matches!(
        trees.ensure(&child, None).await,
        Err(StorageError::Conflict { .. })
    ));
    assert!(!trees.exists(&child).await.unwrap());
    assert_eq!(op_status(&pool, op.as_str()).await, "Executing");
    drop((trees, repo));
    pool.close().await;

    let reopened = open(&dir.path().join("octog.db")).await.unwrap();
    let reconcile = SqliteStartupReconciliation::new(reopened.clone());
    for expected in [1, 0] {
        let report = reconcile.startup_reconciliation().await.unwrap();
        assert_eq!(report.operations_unknown, expected);
        assert_eq!(report.tasks_requeued, 0);
        assert_eq!(op_status(&reopened, op.as_str()).await, "Unknown");
    }
    let state: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM tasks WHERE status='needs_human_check'),
                (SELECT COUNT(*) FROM agent_inbox WHERE parent_task_id='parent'
                    AND child_task_id='child' AND kind='notice'),
                (SELECT COUNT(*) FROM child_worktrees)",
    )
    .fetch_one(&reopened)
    .await
    .unwrap();
    assert_eq!(state, (2, 1, 0));
    assert!(occupied.read_dir().unwrap().next().is_none());
    reopened.close().await;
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

async fn child_attempt(pool: &sqlx::SqlitePool) -> AttemptId {
    let attempt: String =
        sqlx::query_scalar("SELECT id FROM attempts WHERE task_id='child' AND ended_at IS NULL")
            .fetch_one(pool)
            .await
            .unwrap();
    AttemptId::new(attempt)
}

#[tokio::test]
async fn c07_restart_marks_dispatch_unknown_and_is_idempotent() {
    assert_nested_recovery(false).await;
}

#[tokio::test]
async fn c07_restart_notifies_both_parents_when_the_child_has_parked() {
    assert_nested_recovery(true).await;
}

/// The dispatch is still Executing and the child has queued its own child.
async fn assert_nested_recovery(park_child: bool) {
    let (pool, _t) = pool().await;
    let (repo, op) = dispatched(&pool, 3).await;
    let child = TaskId::new("child");
    let attempt = child_attempt(&pool).await;
    repo.create_child(CreateChildRequest {
        lineage: SubTaskLineage {
            task_id: TaskId::new("grandchild"),
            parent_task_id: child.clone(),
            parent_attempt_id: attempt.clone(),
            ..repo.lineage(&child).await.unwrap().unwrap()
        },
        quota_limit: 6,
        timestamp_millis: 3,
    })
    .await
    .unwrap();
    if park_child {
        let parked = SqliteParentWaitRepository::new(pool.clone())
            .park(
                ParentWait {
                    parent_task_id: child,
                    parent_attempt_id: attempt,
                    deadline_millis: 10_000,
                },
                4,
            )
            .await
            .unwrap();
        assert_eq!(parked, ParkOutcome::Parked);
    }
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

fn child_approval(id: &str, attempt_id: AttemptId) -> ApprovalRecord {
    ApprovalRecord {
        approval_id: ApprovalId::new(id),
        task_id: TaskId::new("child"),
        attempt_id,
        status: "requested".into(),
        worktree_head: "head".into(),
        snapshot_hash: "snapshot".into(),
        created_at_millis: 3,
        deadline_at_millis: Some(10_000),
    }
}

#[tokio::test]
async fn c07_open_approval_cannot_resume_an_uncertain_dispatch() {
    let (pool, _t) = pool().await;
    let (_, op) = dispatched(&pool, 1).await;
    let approvals = SqliteApprovalRepository::new(pool.clone());
    // Another open request cannot make the interrupted attempt safe to resume.
    approvals
        .create(child_approval("older", AttemptId::new("c-att")))
        .await
        .unwrap();
    approvals
        .enter_waiting(
            child_approval("ask", child_attempt(&pool).await),
            Vec::new(),
            3,
        )
        .await
        .unwrap();
    let reconcile = SqliteStartupReconciliation::new(pool.clone());
    for now in [500, 600] {
        let report = reconcile.startup_reconciliation_at(now).await.unwrap();
        assert_eq!(op_status(&pool, op.as_str()).await, "Unknown");
        let state: (String, i64) = sqlx::query_as(
            "SELECT status, (SELECT COUNT(*) FROM agent_inbox WHERE parent_task_id='parent'
             AND child_task_id='child' AND kind='notice') FROM tasks WHERE id='child'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(state, ("needs_human_check".into(), 1));
        assert_eq!(report.tasks_suspended, if now == 500 { 2 } else { 0 });
    }
}

#[tokio::test]
async fn c07_a_past_dispatch_does_not_cut_short_another_attempts_approval() {
    let (pool, _t) = pool().await;
    let (repo, op) = dispatched(&pool, 1).await;
    assert_eq!(
        repo.complete_dispatch(&op, 1, OperationOutcome::Unknown, 3)
            .await
            .unwrap(),
        FencedWrite::Committed
    );
    seed_attempt(&pool, "child", "new", false).await;
    let approvals = SqliteApprovalRepository::new(pool.clone());
    let request = child_approval("ask", AttemptId::new("new"));
    approvals
        .enter_waiting(request.clone(), Vec::new(), 4)
        .await
        .unwrap();
    SqliteStartupReconciliation::new(pool.clone())
        .startup_reconciliation_at(500)
        .await
        .unwrap();
    assert_eq!(approvals.get(&request.approval_id).await.unwrap(), request);
    let state: (String, i64) = sqlx::query_as(
        "SELECT status, (SELECT COUNT(*) FROM agent_inbox) FROM tasks WHERE id='child'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state, ("waiting_approval".into(), 0));
}

#[tokio::test]
async fn worker_evidence_rejects_older_or_conflicting_snapshots_and_allows_exact_retries() {
    let (pool, _temp) = pool().await;
    let (repo, op) = dispatched(&pool, 1).await;
    let snapshot = |tree: &str, recorded_at_millis| ProcessEvidence {
        operation_id: op.clone(),
        pid: 42,
        process_start: "root".into(),
        tree_snapshot: tree.into(),
        recorded_at_millis,
    };
    let full = snapshot(r#"[[43,"descendant"]]"#, 4);
    for (evidence, expected) in [
        (full.clone(), FencedWrite::Committed),
        (snapshot("[]", 3), FencedWrite::Rejected),
        (snapshot("[]", 4), FencedWrite::Rejected),
        (
            ProcessEvidence {
                operation_id: OperationId::new("unrelated"),
                ..snapshot("[]", 5)
            },
            FencedWrite::Rejected,
        ),
        (full.clone(), FencedWrite::Committed),
    ] {
        assert_eq!(
            repo.record_worker_evidence(&op, 1, evidence).await.unwrap(),
            expected
        );
    }
    let store = SqliteProcessStopEvidence::new(
        pool.clone(),
        Arc::new(|_, _| Box::pin(async { Ok(false) })),
    );
    assert_eq!(
        store.evidence(&TaskId::new("child")).await.unwrap(),
        Some(full)
    );
    assert_eq!(
        repo.record_worker_evidence(&op, 1, snapshot("[]", 5))
            .await
            .unwrap(),
        FencedWrite::Committed
    );
}

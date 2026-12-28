// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! P23-C orchestration storage tests (Issue #11 C-01, C-03, C-05, C-06, C-07, C-12, C-20, C-21).
//!
//! Real SQLite, real `BEGIN IMMEDIATE` transactions, no mocks on the storage path.

use octog::adapters::storage::sqlite::ledger::{SqliteStartupReconciliation, SqliteTaskLedger};
use octog::adapters::storage::sqlite::orchestration::{
    SqliteAgentInbox, SqliteParentWaitRepository, SqliteProcessStopEvidence,
    SqliteSubTaskRepository,
};
use octog::adapters::storage::sqlite::{migration_delta_after_second_run, open};
use octog::contracts::models::{AttemptId, OperationId, TaskId, TaskStatus};
use octog::contracts::orchestration::{
    AgentInbox, CreateChildOutcome, CreateChildRefusal, CreateChildRequest, DeliveryOutcome,
    DispatchRecord, DispatchRefusal, FencedWrite, InboxDelivery, InboxKind, ParentWait,
    ParentWaitRepository, ParkOutcome, ProcessEvidence, ProcessStopEvidence, Purpose, StopVerdict,
    StopVerdictReason, SubTaskLineage, SubTaskRepository, TimeoutOutcome, WakeOutcome,
};
use octog::contracts::ports::{CreateTaskRequest, TaskRepository};
use sqlx::SqlitePool;
use std::future::Future;
use std::pin::Pin;
use tempfile::TempDir;

async fn pool() -> (SqlitePool, TempDir) {
    let temp = TempDir::new().expect("temp dir");
    let pool = open(&temp.path().join("octog.db"))
        .await
        .expect("open pool");
    assert_eq!(
        migration_delta_after_second_run(&pool)
            .await
            .expect("migrate"),
        0
    );
    (pool, temp)
}

async fn seed_task(pool: &SqlitePool, id: &str, status: &str) {
    sqlx::query("INSERT INTO tasks (id, status, updated_at, created_at) VALUES (?, ?, 0, 0)")
        .bind(id)
        .bind(status)
        .execute(pool)
        .await
        .expect("seed task");
}

async fn seed_attempt(pool: &SqlitePool, task: &str, attempt: &str, ended: bool) {
    let session = format!("session-{attempt}");
    sqlx::query("INSERT INTO sessions (id, created_at) VALUES (?, 0)")
        .bind(&session)
        .execute(pool)
        .await
        .expect("seed session");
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
    .expect("seed attempt");
}

async fn status(pool: &SqlitePool, id: &str) -> String {
    sqlx::query_scalar::<_, String>("SELECT status FROM tasks WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("status")
}

fn lineage(child: &str, parent: &str, attempt: &str, title: &str, agent: &str) -> SubTaskLineage {
    SubTaskLineage {
        task_id: TaskId::new(child),
        parent_task_id: TaskId::new(parent),
        parent_attempt_id: AttemptId::new(attempt),
        root_task_id: TaskId::new(parent),
        title: title.to_string(),
        agent: agent.to_string(),
        purpose: Purpose::Implement,
        snapshot_hash: "hash".to_string(),
        prompt: format!("do {title}"),
    }
}

fn evidence(operation: &str, pid: u32, start: &str, tree: &str, at: u64) -> ProcessEvidence {
    ProcessEvidence {
        operation_id: OperationId::new(operation),
        pid,
        process_start: start.to_string(),
        tree_snapshot: tree.to_string(),
        recorded_at_millis: at,
    }
}

fn probe(
    alive: &[(&str, u32, &str)],
) -> octog::adapters::storage::sqlite::orchestration::ProcessProbe {
    let alive: Vec<(u32, String)> = alive
        .iter()
        .map(|(_, pid, start)| (*pid, (*start).to_string()))
        .collect();
    std::sync::Arc::new(move |pid, start| {
        let alive = alive.clone();
        Box::pin(async move {
            if start == "fault" {
                Err(())
            } else {
                Ok(alive.contains(&(pid, start)))
            }
        }) as Pin<Box<dyn Future<Output = Result<bool, ()>> + Send>>
    })
}

fn faulting_probe() -> octog::adapters::storage::sqlite::orchestration::ProcessProbe {
    std::sync::Arc::new(|_pid, _start| {
        Box::pin(async { Err(()) }) as Pin<Box<dyn Future<Output = Result<bool, ()>> + Send>>
    })
}

/// C-18: the SQLite verdict mapping is fail-closed — TreeGone is the only Confirmed path,
/// any recorded identity alive keeps the tree Alive, and a probe fault never confirms.
#[tokio::test]
async fn c18_stop_evidence_verdict_mapping() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "child-c18", "running").await;
    seed_attempt(&pool, "child-c18", "att-c18", false).await;
    sqlx::query("INSERT INTO operations (id, task_id, status, args_hash, created_at, attempt_id) VALUES ('op', 'child-c18', 'Executing', 'hash', 0, 'att-c18')")
        .execute(&pool)
        .await
        .expect("seed operation");
    sqlx::query("INSERT INTO dispatches (operation_id, parent_task_id, parent_attempt_id, child_task_id, session_id, engine_id, fencing_token, seq, created_at_millis) VALUES ('op', 'child-c18', 'att-c18', 'child-c18', 's', 'acp:pi', 1, 1, 0)")
        .execute(&pool)
        .await
        .expect("seed dispatch");
    let evidence_store = SqliteProcessStopEvidence::new(pool.clone(), probe(&[]));
    let op = OperationId::new("op");
    let repo = SqliteSubTaskRepository::new(pool.clone());
    let child = TaskId::new("child-c18");

    let record = async |snapshot: ProcessEvidence| {
        assert_eq!(
            repo.record_worker_evidence(&op, 1, snapshot).await.unwrap(),
            FencedWrite::Committed
        );
    };

    // The standalone probe has no spawn record to check.
    assert_eq!(
        evidence_store.verdict_reason(&child).await.unwrap(),
        StopVerdictReason::TreeGone
    );
    assert_eq!(
        evidence_store.is_stopped(&child).await.unwrap(),
        StopVerdict::Confirmed
    );

    // Root gone, descendant gone: whole tree confirmed.
    record(evidence("op", 10, "root-start", "[]", 1)).await;
    assert_eq!(
        evidence_store.verdict_reason(&child).await.unwrap(),
        StopVerdictReason::TreeGone
    );

    // A descendant alive with its recorded identity: first alive PID is reported.
    let alive =
        SqliteProcessStopEvidence::new(pool.clone(), probe(&[("op", 11, "descendant-start")]));
    record(evidence(
        "op",
        10,
        "root-start",
        "[[11,\"descendant-start\"]]",
        2,
    ))
    .await;
    assert_eq!(
        alive.verdict_reason(&child).await.unwrap(),
        StopVerdictReason::TrackedProcessAlive { pid: 11 }
    );
    assert_eq!(alive.is_stopped(&child).await.unwrap(), StopVerdict::Alive);

    // Empty recorded identity: the worker died before its handle was recorded.
    record(evidence("op", 10, "", "[]", 3)).await;
    assert_eq!(
        evidence_store.verdict_reason(&child).await.unwrap(),
        StopVerdictReason::NoIdentity
    );
    assert_eq!(
        evidence_store.is_stopped(&child).await.unwrap(),
        StopVerdict::Unconfirmed
    );

    // Probe fault: the tree state is unknown and never confirmed.
    let fault = SqliteProcessStopEvidence::new(pool.clone(), faulting_probe());
    record(evidence("op", 10, "root-start", "[]", 4)).await;
    assert_eq!(
        fault.verdict_reason(&child).await.unwrap(),
        StopVerdictReason::ProbeFault
    );
    assert_eq!(
        fault.is_stopped(&child).await.unwrap(),
        StopVerdict::Unconfirmed
    );

    // Unreadable descendants must never be treated as an empty tree.
    record(evidence("op", 10, "root-start", "invalid", 5)).await;
    assert_eq!(
        evidence_store.verdict_reason(&child).await.unwrap(),
        StopVerdictReason::ProbeFault
    );
    record(evidence("op", 10, "root-start", r#"[[11,""]]"#, 6)).await;
    assert_eq!(
        evidence_store.verdict_reason(&child).await.unwrap(),
        StopVerdictReason::NoIdentity
    );
}

/// C-01: the stored lineage round-trips the snapshot hash and the prompt the child runs on.
#[tokio::test]
async fn c01_lineage_round_trips_snapshot_and_prompt() {
    let (pool, _temp) = pool().await;
    let repo = SqliteSubTaskRepository::new(pool.clone());
    running_parent(&pool, "parent", "att").await;
    repo.create_child(CreateChildRequest {
        lineage: lineage("child", "parent", "att", "review-auth", "acp:pi"),
        quota_limit: 6,
        timestamp_millis: 1,
    })
    .await
    .expect("create");
    let stored = repo
        .lineage(&TaskId::new("child"))
        .await
        .unwrap()
        .expect("lineage row");
    assert_eq!(stored.snapshot_hash, "hash");
    assert_eq!(stored.prompt, "do review-auth");
    assert_eq!(
        repo.children(&TaskId::new("parent")).await.unwrap()[0].prompt,
        "do review-auth"
    );
}

async fn running_parent(pool: &SqlitePool, parent: &str, attempt: &str) {
    seed_task(pool, parent, "running").await;
    seed_attempt(pool, parent, attempt, false).await;
}

/// C-01: the unique slot is `(parent_task_id, title)`; `agent` is an attribute.
#[tokio::test]
async fn c01_slot_is_parent_and_title_not_agent() {
    let (pool, _temp) = pool().await;
    let repo = SqliteSubTaskRepository::new(pool.clone());
    running_parent(&pool, "parent", "att").await;

    let first = repo
        .create_child(CreateChildRequest {
            lineage: lineage("child-1", "parent", "att", "review-auth", "acp:pi"),
            quota_limit: 6,
            timestamp_millis: 1,
        })
        .await
        .expect("first create");
    assert!(matches!(first, CreateChildOutcome::Created(_)));

    // Same (agent, title) again: a new Attempt of the same child, no second child.
    let second = repo
        .create_child(CreateChildRequest {
            lineage: lineage("child-2", "parent", "att", "review-auth", "acp:pi"),
            quota_limit: 6,
            timestamp_millis: 2,
        })
        .await
        .expect("second create");
    match second {
        CreateChildOutcome::Existing(existing) => {
            assert_eq!(existing.task_id.as_str(), "child-1");
            assert_eq!(existing.agent, "acp:pi");
        }
        other => panic!("expected the existing slot, got {other:?}"),
    }
    let children = repo
        .children(&TaskId::new("parent"))
        .await
        .expect("children");
    assert_eq!(children.len(), 1);

    // Same title, different agent, same parent: still the same slot (no silent second child).
    let third = repo
        .create_child(CreateChildRequest {
            lineage: lineage("child-3", "parent", "att", "review-auth", "acp:claude"),
            quota_limit: 6,
            timestamp_millis: 3,
        })
        .await
        .expect("third create");
    assert!(matches!(third, CreateChildOutcome::Existing(_)));

    // Different parent: independent child.
    running_parent(&pool, "parent-2", "att-2").await;
    let fourth = repo
        .create_child(CreateChildRequest {
            lineage: lineage("child-4", "parent-2", "att-2", "review-auth", "acp:pi"),
            quota_limit: 6,
            timestamp_millis: 4,
        })
        .await
        .expect("fourth create");
    assert!(matches!(fourth, CreateChildOutcome::Created(_)));
    assert_eq!(
        repo.children(&TaskId::new("parent-2")).await.unwrap().len(),
        1
    );
}

/// C-01: the database enforces `(parent_task_id, title)` uniqueness on its own.
#[tokio::test]
async fn c01_db_rejects_a_duplicate_slot() {
    let (pool, _temp) = pool().await;
    running_parent(&pool, "parent", "att").await;
    seed_task(&pool, "a", "queued").await;
    seed_task(&pool, "b", "queued").await;
    let insert = |child: &'static str| {
        sqlx::query(
            "INSERT INTO subtasks
             (task_id, parent_task_id, parent_attempt_id, root_task_id, title, agent, purpose,
              snapshot_hash, created_at_millis)
             VALUES (?, 'parent', 'att', 'parent', 'same-title', 'acp:pi', 'implement', 'h', 0)",
        )
        .bind(child)
    };
    insert("a").execute(&pool).await.expect("first row");
    let duplicate = insert("b").execute(&pool).await;
    assert!(
        duplicate.is_err(),
        "the unique slot must be enforced by SQLite"
    );
}

/// C-03: 5 / 6 / 7 dispatches in one parent Attempt; a new parent Attempt resets.
#[tokio::test]
async fn c03_quota_counts_per_parent_attempt_and_resets_on_new_attempt() {
    let (pool, _temp) = pool().await;
    let repo = SqliteSubTaskRepository::new(pool.clone());
    running_parent(&pool, "parent", "att-1").await;
    for index in 1..=6 {
        let outcome = repo
            .create_child(CreateChildRequest {
                lineage: lineage(
                    &format!("child-{index}"),
                    "parent",
                    "att-1",
                    &format!("title-{index}"),
                    "acp:pi",
                ),
                quota_limit: 6,
                timestamp_millis: index,
            })
            .await
            .unwrap_or_else(|error| panic!("dispatch {index} must be allowed: {error}"));
        assert!(matches!(outcome, CreateChildOutcome::Created(_)));
    }
    let seventh = repo
        .create_child(CreateChildRequest {
            lineage: lineage("child-7", "parent", "att-1", "title-7", "acp:pi"),
            quota_limit: 6,
            timestamp_millis: 7,
        })
        .await;
    assert!(
        matches!(
            seventh,
            Err(CreateChildRefusal::QuotaExhausted { used: 6, limit: 6 })
        ),
        "the 7th dispatch must be a typed quota refusal, got {seventh:?}"
    );
    assert_eq!(
        repo.quota_used(&TaskId::new("parent"), &AttemptId::new("att-1"))
            .await
            .unwrap(),
        6
    );

    // New parent Attempt: the quota resets.
    seed_attempt(&pool, "parent", "att-2", false).await;
    assert_eq!(
        repo.quota_used(&TaskId::new("parent"), &AttemptId::new("att-2"))
            .await
            .unwrap(),
        0
    );
    let fresh = repo
        .create_child(CreateChildRequest {
            lineage: lineage("child-8", "parent", "att-2", "title-8", "acp:pi"),
            quota_limit: 6,
            timestamp_millis: 8,
        })
        .await
        .expect("new Attempt has a fresh quota");
    assert!(matches!(fresh, CreateChildOutcome::Created(_)));
}

/// C-03: two concurrent senders cannot exceed the limit; the counter survives restart.
#[tokio::test]
async fn c03_concurrent_senders_cannot_exceed_the_limit_and_quota_survives_restart() {
    let temp = TempDir::new().expect("temp dir");
    let path = temp.path().join("octog.db");
    let pool = open(&path).await.expect("open pool");
    migration_delta_after_second_run(&pool)
        .await
        .expect("migrate");
    running_parent(&pool, "parent", "att").await;

    let mut handles = Vec::new();
    for sender in 0..2 {
        let repo = SqliteSubTaskRepository::new(pool.clone());
        handles.push(tokio::spawn(async move {
            let mut created = 0;
            for index in 0..6 {
                let title = format!("s{sender}-{index}");
                let outcome = repo
                    .create_child(CreateChildRequest {
                        lineage: lineage(
                            &format!("child-{title}"),
                            "parent",
                            "att",
                            &title,
                            "acp:pi",
                        ),
                        quota_limit: 6,
                        timestamp_millis: 1,
                    })
                    .await;
                if matches!(outcome, Ok(CreateChildOutcome::Created(_))) {
                    created += 1;
                }
            }
            created
        }));
    }
    let mut total = 0;
    for handle in handles {
        total += handle.await.expect("sender task");
    }
    assert_eq!(total, 6, "concurrency must never exceed the quota");

    // Restart: reopen the same file and read the counter back.
    pool.close().await;
    let reopened = open(&path).await.expect("reopen pool");
    let repo = SqliteSubTaskRepository::new(reopened.clone());
    assert_eq!(
        repo.quota_used(&TaskId::new("parent"), &AttemptId::new("att"))
            .await
            .unwrap(),
        6
    );
    let seventh = repo
        .create_child(CreateChildRequest {
            lineage: lineage(
                "child-after-restart",
                "parent",
                "att",
                "after-restart",
                "acp:pi",
            ),
            quota_limit: 6,
            timestamp_millis: 9,
        })
        .await;
    assert!(seventh.is_err(), "the quota must survive a restart");
}

/// C-03: re-entering an existing slot is one dispatch and is charged like a creation.
#[tokio::test]
async fn c03_reentering_a_slot_is_charged_to_the_parent_attempt() {
    let (pool, _temp) = pool().await;
    let repo = SqliteSubTaskRepository::new(pool.clone());
    running_parent(&pool, "parent", "att").await;
    for index in 1..=3 {
        repo.create_child(CreateChildRequest {
            lineage: lineage(
                &format!("child-{index}"),
                "parent",
                "att",
                &format!("t{index}"),
                "a",
            ),
            quota_limit: 6,
            timestamp_millis: index,
        })
        .await
        .expect("create");
    }
    // Three re-entries of existing slots consume the remaining three dispatches.
    for index in 1..=3 {
        let outcome = repo
            .create_child(CreateChildRequest {
                lineage: lineage("unused", "parent", "att", &format!("t{index}"), "a"),
                quota_limit: 6,
                timestamp_millis: 10 + index,
            })
            .await
            .expect("re-entry is allowed while quota remains");
        assert!(matches!(outcome, CreateChildOutcome::Existing(_)));
    }
    assert_eq!(
        repo.quota_used(&TaskId::new("parent"), &AttemptId::new("att"))
            .await
            .unwrap(),
        6
    );
    let seventh = repo
        .create_child(CreateChildRequest {
            lineage: lineage("unused", "parent", "att", "t1", "a"),
            quota_limit: 6,
            timestamp_millis: 20,
        })
        .await;
    assert!(
        seventh.is_err(),
        "the exhausted quota also refuses re-entry"
    );
    // No phantom child was created by the refused re-entries.
    assert_eq!(
        repo.children(&TaskId::new("parent")).await.unwrap().len(),
        3
    );
}

/// C-06 / C-21: parking releases the locks; wake is coalesced per parent Attempt.
#[tokio::test]
async fn c06_park_releases_locks_and_wake_is_coalesced() {
    let (pool, _temp) = pool().await;
    let waits = SqliteParentWaitRepository::new(pool.clone());
    running_parent(&pool, "parent", "att").await;
    sqlx::query(
        "INSERT INTO resource_locks (key, owner_task_id, owner_attempt_id, expires_at) \
         VALUES ('wt', 'parent', 'att', 9999)",
    )
    .execute(&pool)
    .await
    .expect("lock");

    assert_eq!(
        waits
            .park(
                ParentWait {
                    parent_task_id: TaskId::new("parent"),
                    parent_attempt_id: AttemptId::new("att"),
                    deadline_millis: 5_000,
                },
                10,
            )
            .await
            .unwrap(),
        ParkOutcome::Parked
    );
    assert_eq!(status(&pool, "parent").await, "waiting_children");
    let locks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM resource_locks")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(locks, 0, "parking must release the parent's locks");
    assert_eq!(
        waits
            .wake(&TaskId::new("parent"), &AttemptId::new("stale"), 19)
            .await
            .unwrap(),
        WakeOutcome::NotParked
    );
    assert_eq!(status(&pool, "parent").await, "waiting_children");

    assert_eq!(
        waits
            .wake(&TaskId::new("parent"), &AttemptId::new("att"), 20)
            .await
            .unwrap(),
        WakeOutcome::Woken
    );
    assert_eq!(status(&pool, "parent").await, "queued");
    assert_eq!(
        waits
            .wake(&TaskId::new("parent"), &AttemptId::new("att"), 21)
            .await
            .unwrap(),
        WakeOutcome::AlreadyWoken,
        "a second wake of the same batch must be deduplicated"
    );
    assert_eq!(status(&pool, "parent").await, "queued");
}

/// C-21: a timeout that races a wake observes the wake; the deadline is never reset.
#[tokio::test]
async fn c21_timeout_races_wake_with_compare_and_set() {
    let (pool, _temp) = pool().await;
    let waits = SqliteParentWaitRepository::new(pool.clone());
    running_parent(&pool, "parent", "att").await;
    waits
        .park(
            ParentWait {
                parent_task_id: TaskId::new("parent"),
                parent_attempt_id: AttemptId::new("att"),
                deadline_millis: 100,
            },
            10,
        )
        .await
        .unwrap();

    // Before the deadline: pending, status unchanged, deadline unchanged.
    assert_eq!(
        waits.time_out(&TaskId::new("parent"), 99).await.unwrap(),
        TimeoutOutcome::Pending
    );
    assert_eq!(status(&pool, "parent").await, "waiting_children");
    assert_eq!(
        waits
            .wait(&TaskId::new("parent"))
            .await
            .unwrap()
            .unwrap()
            .deadline_millis,
        100
    );

    // Wake commits first: the timeout then sees the parent is no longer parked.
    waits
        .wake(&TaskId::new("parent"), &AttemptId::new("att"), 150)
        .await
        .unwrap();
    assert_eq!(
        waits.time_out(&TaskId::new("parent"), 150).await.unwrap(),
        TimeoutOutcome::NotParked
    );
    assert_eq!(status(&pool, "parent").await, "queued");

    // Timeout first, wake second: the wake must not produce a second transition.
    running_parent(&pool, "parent-2", "att-2").await;
    waits
        .park(
            ParentWait {
                parent_task_id: TaskId::new("parent-2"),
                parent_attempt_id: AttemptId::new("att-2"),
                deadline_millis: 100,
            },
            10,
        )
        .await
        .unwrap();
    assert_eq!(
        waits.time_out(&TaskId::new("parent-2"), 200).await.unwrap(),
        TimeoutOutcome::TimedOut
    );
    assert_eq!(status(&pool, "parent-2").await, "needs_human_check");
    assert_eq!(
        waits
            .wake(&TaskId::new("parent-2"), &AttemptId::new("att-2"), 201)
            .await
            .unwrap(),
        WakeOutcome::AlreadyWoken,
        "a timed-out batch produces no wake"
    );
}

/// C-12: inbox delivery is idempotent per `(parent, key)`; consumed entries are not re-enqueued.
#[tokio::test]
async fn c12_inbox_delivery_is_idempotent() {
    let (pool, _temp) = pool().await;
    let inbox = SqliteAgentInbox::new(pool.clone());
    seed_task(&pool, "parent", "running").await;
    seed_task(&pool, "child", "completed").await;
    let delivery = || InboxDelivery {
        parent_task_id: TaskId::new("parent"),
        key: "child-done-1".to_string(),
        child_task_id: TaskId::new("child"),
        kind: InboxKind::Completed,
        timestamp_millis: 1,
    };
    assert_eq!(
        inbox.deliver(delivery()).await.unwrap(),
        DeliveryOutcome::Delivered
    );
    assert_eq!(
        inbox.deliver(delivery()).await.unwrap(),
        DeliveryOutcome::Duplicate,
        "the same completion delivered twice has one effect"
    );
    assert_eq!(inbox.unread(&TaskId::new("parent")).await.unwrap().len(), 1);
    assert_eq!(
        inbox
            .consume(&TaskId::new("parent"), &["child-done-1".to_string()], 2)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        inbox.deliver(delivery()).await.unwrap(),
        DeliveryOutcome::Duplicate,
        "a consumed entry is not re-enqueued"
    );
    assert!(
        inbox
            .unread(&TaskId::new("parent"))
            .await
            .unwrap()
            .is_empty()
    );
}

/// C-20: every orchestration write of one parent gets a monotonic sequence; inbox reads
/// observe a prefix (a completion never appears without its child creation).
#[tokio::test]
async fn c20_causal_sequence_is_monotonic_per_parent() {
    let (pool, _temp) = pool().await;
    let repo = SqliteSubTaskRepository::new(pool.clone());
    let inbox = SqliteAgentInbox::new(pool.clone());
    running_parent(&pool, "parent", "att").await;
    for index in 1..=2 {
        repo.create_child(CreateChildRequest {
            lineage: lineage(
                &format!("child-{index}"),
                "parent",
                "att",
                &format!("t{index}"),
                "acp:pi",
            ),
            quota_limit: 6,
            timestamp_millis: index,
        })
        .await
        .expect("create");
    }
    let seq_after_create: i64 = sqlx::query_scalar(
        "SELECT last_seq FROM orchestration_seq WHERE parent_task_id = 'parent'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(seq_after_create, 2);
    inbox
        .deliver(InboxDelivery {
            parent_task_id: TaskId::new("parent"),
            key: "done-1".to_string(),
            child_task_id: TaskId::new("child-1"),
            kind: InboxKind::Completed,
            timestamp_millis: 3,
        })
        .await
        .unwrap();
    let unread = inbox.unread(&TaskId::new("parent")).await.unwrap();
    assert_eq!(
        unread[0].seq, 3,
        "the completion is sequenced after the creations"
    );
    let events = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM task_events WHERE task_id = 'parent' AND kind = 'child_created'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(events, 2, "a reader at seq 3 has observed both creations");
}

/// C-02: the dispatch reservation commits `Executing` + the mapping before the worker starts.
#[tokio::test]
async fn c02_dispatch_commits_executing_and_mapping_before_start() {
    let (pool, _temp) = pool().await;
    let repo = SqliteSubTaskRepository::new(pool.clone());
    running_parent(&pool, "parent", "att").await;
    seed_task(&pool, "child", "queued").await;
    seed_attempt(&pool, "child", "child-att", true).await;
    let reservation = repo
        .reserve_dispatch(
            DispatchRecord {
                operation_id: OperationId::new("op-1"),
                parent_task_id: TaskId::new("parent"),
                parent_attempt_id: AttemptId::new("att"),
                child_task_id: TaskId::new("child"),
                session_id: "session-child-att".to_string(),
                engine_id: "acp:pi".to_string(),
                fencing_token: 1,
                seq: 0,
            },
            "session-child-att".to_string(),
            "acp:pi".to_string(),
            6,
            1,
        )
        .await
        .expect("reserve dispatch");
    assert_eq!(reservation.dispatch.seq, 1);
    let operation_status: String =
        sqlx::query_scalar("SELECT status FROM operations WHERE id = 'op-1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(operation_status, "Executing");
    let mapped = repo
        .dispatch_by_operation(&OperationId::new("op-1"))
        .await
        .unwrap()
        .expect("mapping row");
    assert_eq!(mapped.child_task_id.as_str(), "child");
    assert_eq!(mapped.session_id, "session-child-att");
    assert_eq!(mapped.engine_id, "acp:pi");
}

/// C-08: a live previous Attempt makes the child Busy immediately.
#[tokio::test]
async fn c08_live_previous_attempt_is_busy() {
    let (pool, _temp) = pool().await;
    let repo = SqliteSubTaskRepository::new(pool.clone());
    running_parent(&pool, "parent", "att").await;
    seed_task(&pool, "child", "running").await;
    seed_attempt(&pool, "child", "child-att", false).await;
    let refused = repo
        .reserve_dispatch(
            DispatchRecord {
                operation_id: OperationId::new("op-busy"),
                parent_task_id: TaskId::new("parent"),
                parent_attempt_id: AttemptId::new("att"),
                child_task_id: TaskId::new("child"),
                session_id: "s".to_string(),
                engine_id: "acp:pi".to_string(),
                fencing_token: 1,
                seq: 0,
            },
            "s".to_string(),
            "acp:pi".to_string(),
            6,
            1,
        )
        .await;
    assert!(
        matches!(refused, Err(DispatchRefusal::Busy { .. })),
        "a live previous Attempt must return Busy, got {refused:?}"
    );
}

async fn create_queued_child(pool: &SqlitePool) {
    running_parent(pool, "parent", "att").await;
    SqliteSubTaskRepository::new(pool.clone())
        .create_child(CreateChildRequest {
            lineage: lineage("child", "parent", "att", "t", "acp:pi"),
            quota_limit: 6,
            timestamp_millis: 1,
        })
        .await
        .unwrap();
    assert_eq!(status(pool, "child").await, "queued");
}

async fn assert_child_recovery(pool: &SqlitePool, parked: bool) {
    let reconcile = SqliteStartupReconciliation::new(pool.clone());
    let inbox = SqliteAgentInbox::new(pool.clone());
    let first = reconcile.startup_reconciliation_at(500).await.unwrap();
    assert_eq!(first.tasks_suspended, if parked { 2 } else { 1 });
    assert_eq!(first.tasks_requeued, if parked { 0 } else { 1 });
    assert_recovery_records(pool, &inbox, parked).await;
    let second = reconcile.startup_reconciliation_at(600).await.unwrap();
    assert_eq!((second.tasks_suspended, second.tasks_requeued), (0, 0));
    assert_recovery_records(pool, &inbox, parked).await;
}

async fn assert_recovery_records(pool: &SqlitePool, inbox: &SqliteAgentInbox, parked: bool) {
    assert_eq!(
        status(pool, "parent").await,
        if parked {
            "needs_human_check"
        } else {
            "queued"
        }
    );
    assert_eq!(status(pool, "child").await, "needs_human_check");
    let notified: Vec<String> = sqlx::query_scalar(
        "SELECT t.id FROM tasks t JOIN task_events e ON e.task_id=t.id
         JOIN outbox o ON o.payload=e.payload AND o.created_at=e.created_at
         WHERE e.kind='reconciled' AND e.created_at=500 AND t.updated_at=500
           AND o.topic='task.lifecycle' ORDER BY t.id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(notified, ["child", "parent"]);
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM task_events WHERE kind='reconciled'),
                (SELECT COUNT(*) FROM outbox WHERE topic='task.lifecycle')",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(counts, (2, 2));
    let unread = inbox.unread(&TaskId::new("parent")).await.unwrap();
    assert_eq!(unread.len(), 1);
    assert_eq!(unread[0].kind, InboxKind::Notice);
    assert_eq!(unread[0].child_task_id.as_str(), "child");
}

/// C-07: child creation committed but the parent has not parked or dispatched it.
#[tokio::test]
async fn c07_restart_before_parent_parks() {
    let (pool, _temp) = pool().await;
    create_queued_child(&pool).await;
    seed_task(&pool, "unrelated", "queued").await;
    assert_child_recovery(&pool, false).await;
    assert_eq!(status(&pool, "unrelated").await, "queued");
    let reason: String = sqlx::query_scalar(
        "SELECT json_extract(payload, '$.reason') FROM task_events
         WHERE task_id='child' AND kind='reconciled'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(reason, "queued_child_at_restart");
    let activity: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM dispatches), (SELECT COUNT(*) FROM child_processes),
                (SELECT COUNT(*) FROM operations)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(activity, (0, 0, 0));
}

#[tokio::test]
async fn c07_parked_parent_at_restart_is_not_replayed() {
    let (pool, _temp) = pool().await;
    create_queued_child(&pool).await;
    SqliteParentWaitRepository::new(pool.clone())
        .park(
            ParentWait {
                parent_task_id: TaskId::new("parent"),
                parent_attempt_id: AttemptId::new("att"),
                deadline_millis: 9_000_000,
            },
            2,
        )
        .await
        .unwrap();
    assert_child_recovery(&pool, true).await;
}

#[tokio::test]
async fn c07_a_new_interruption_after_human_resume_has_its_own_notice() {
    let (pool, _temp) = pool().await;
    create_queued_child(&pool).await;
    let reconcile = SqliteStartupReconciliation::new(pool.clone());
    let inbox = SqliteAgentInbox::new(pool.clone());
    let parent = TaskId::new("parent");
    reconcile.startup_reconciliation_at(500).await.unwrap();
    let first = inbox.unread(&parent).await.unwrap();
    assert_eq!(first.len(), 1);
    inbox
        .consume(&parent, std::slice::from_ref(&first[0].key), 510)
        .await
        .unwrap();
    SqliteTaskLedger::new(pool)
        .commit_transition(octog::contracts::ports::TaskTransition {
            task_id: TaskId::new("child"),
            from: TaskStatus::NeedsHumanCheck,
            to: TaskStatus::Queued,
            event_kind: "human_resume".into(),
            event_payload: "{}".into(),
            outbox_event_id: "resume".into(),
            outbox_topic: "task.lifecycle".into(),
            timestamp_millis: 520,
        })
        .await
        .unwrap();
    reconcile.startup_reconciliation_at(600).await.unwrap();
    let second = inbox.unread(&parent).await.unwrap();
    assert_eq!(second.len(), 1);
    assert_ne!(second[0].key, first[0].key);
}

#[tokio::test]
async fn c07_preexisting_inbox_keys_cannot_block_or_hide_a_recovery_notice() {
    let (pool, _temp) = pool().await;
    create_queued_child(&pool).await;
    seed_task(&pool, "other", "completed").await;
    let parent = TaskId::new("parent");
    let inbox = SqliteAgentInbox::new(pool.clone());
    let key = "task-reconciled-child-1";
    for existing in [key.to_string(), format!("{key}:1")] {
        inbox
            .deliver(InboxDelivery {
                parent_task_id: parent.clone(),
                key: existing,
                child_task_id: TaskId::new("other"),
                kind: InboxKind::Completed,
                timestamp_millis: 2,
            })
            .await
            .unwrap();
    }
    assert_eq!(inbox.consume(&parent, &[key.into()], 3).await.unwrap(), 1);
    let reconcile = SqliteStartupReconciliation::new(pool.clone());
    for now in [500, 600] {
        reconcile.startup_reconciliation_at(now).await.unwrap();
        assert_eq!(status(&pool, "child").await, "needs_human_check");
        let unread = inbox.unread(&parent).await.unwrap();
        assert_eq!(unread.len(), 2);
        assert_eq!(unread[0].child_task_id.as_str(), "other");
        assert_eq!(unread[0].kind, InboxKind::Completed);
        assert_eq!(unread[1].child_task_id.as_str(), "child");
        assert_eq!(unread[1].kind, InboxKind::Notice);
        assert_eq!(unread[1].seq, unread[0].seq + 1);
    }
}

#[tokio::test]
async fn c07_inbox_failure_rolls_back_recovery_and_allows_retry() {
    let (pool, _temp) = pool().await;
    create_queued_child(&pool).await;
    sqlx::query(
        "CREATE TRIGGER fail_notice AFTER INSERT ON agent_inbox
         BEGIN SELECT RAISE(ABORT, 'injected notice failure'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    SqliteStartupReconciliation::new(pool.clone())
        .startup_reconciliation_at(400)
        .await
        .expect_err("inbox failure must abort startup");
    assert_eq!(status(&pool, "parent").await, "running");
    assert_eq!(status(&pool, "child").await, "queued");
    let writes: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM task_events WHERE kind='reconciled'),
                (SELECT COUNT(*) FROM outbox WHERE topic='task.lifecycle'),
                (SELECT COUNT(*) FROM agent_inbox),
                (SELECT last_seq FROM orchestration_seq WHERE parent_task_id='parent')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(writes, (0, 0, 0, 1), "only child creation took a sequence");
    sqlx::query("DROP TRIGGER fail_notice")
        .execute(&pool)
        .await
        .unwrap();
    assert_child_recovery(&pool, false).await;
}

/// C-17: the existing FSM edges are unchanged and the parked state has no human-resume edge.
#[tokio::test]
async fn c17_task_ledger_refuses_waiting_children_to_completed() {
    let (pool, _temp) = pool().await;
    let tasks = SqliteTaskLedger::new(pool.clone());
    tasks
        .create(CreateTaskRequest {
            task_id: TaskId::new("task"),
            status: TaskStatus::Created,
            created_at_millis: 0,
        })
        .await
        .unwrap();
    for to in [
        TaskStatus::Queued,
        TaskStatus::Running,
        TaskStatus::WaitingChildren,
    ] {
        tasks
            .commit_transition(octog::contracts::ports::TaskTransition {
                task_id: TaskId::new("task"),
                from: status_enum(&pool, "task").await,
                to,
                event_kind: "step".to_string(),
                event_payload: "{}".to_string(),
                outbox_event_id: format!("e-{to}"),
                outbox_topic: "t".to_string(),
                timestamp_millis: 1,
            })
            .await
            .unwrap_or_else(|error| panic!("legal step to {to}: {error}"));
    }
    let illegal = tasks
        .commit_transition(octog::contracts::ports::TaskTransition {
            task_id: TaskId::new("task"),
            from: TaskStatus::WaitingChildren,
            to: TaskStatus::Completed,
            event_kind: "done".to_string(),
            event_payload: "{}".to_string(),
            outbox_event_id: "e-done".to_string(),
            outbox_topic: "t".to_string(),
            timestamp_millis: 2,
        })
        .await;
    assert!(
        illegal.is_err(),
        "WaitingChildren -> Completed must stay illegal"
    );
    assert_eq!(status(&pool, "task").await, "waiting_children");
}

async fn status_enum(pool: &SqlitePool, id: &str) -> TaskStatus {
    TaskStatus::parse(&status(pool, id).await).expect("known status")
}

#[tokio::test]
async fn regression_cancel_commit_refuses_a_pending_child() {
    let (pool, _temp) = pool().await;
    create_queued_child(&pool).await;
    // Simulate a child created after the caller enumerated the descendants.
    let result = SqliteTaskLedger::new(pool.clone())
        .commit_transition(octog::contracts::ports::TaskTransition {
            task_id: TaskId::new("parent"),
            from: TaskStatus::Running,
            to: TaskStatus::Cancelled,
            event_kind: "task.cancelled".into(),
            event_payload: "{}".into(),
            outbox_event_id: "cancel-parent".into(),
            outbox_topic: "task.lifecycle".into(),
            timestamp_millis: 10,
        })
        .await;
    assert!(matches!(
        result,
        Err(octog::contracts::errors::StorageError::Conflict { .. })
    ));
    assert_eq!(status(&pool, "parent").await, "running");
    assert_eq!(status(&pool, "child").await, "queued");
}

#[tokio::test]
async fn review_late_wake_requires_a_cascade_and_a_suspended_child() {
    use octog::contracts::errors::StorageError;
    use octog::contracts::ports::TaskTransition;

    let (pool, _temp) = pool().await;
    create_queued_child(&pool).await;
    let ledger = SqliteTaskLedger::new(pool.clone());
    let waits = SqliteParentWaitRepository::new(pool.clone());
    let parent = TaskId::new("parent");
    let attempt = AttemptId::new("att");
    let wait = ParentWait {
        parent_task_id: parent.clone(),
        parent_attempt_id: attempt.clone(),
        deadline_millis: 5000,
    };
    assert_eq!(waits.park(wait, 10).await.unwrap(), ParkOutcome::Parked);
    let request = TaskTransition {
        task_id: parent.clone(),
        from: TaskStatus::WaitingChildren,
        to: TaskStatus::NeedsHumanCheck,
        event_kind: "cancel_unconfirmed".into(),
        event_payload: "{}".into(),
        outbox_event_id: "late-cancel".into(),
        outbox_topic: "task.orchestration".into(),
        timestamp_millis: 30,
    };
    // A wake lands between the orchestrator's last read and the ledger transaction.
    assert_eq!(
        waits.wake(&parent, &attempt, 20).await.unwrap(),
        WakeOutcome::Woken
    );
    assert!(matches!(
        ledger.commit_cancellation(request.clone(), None).await,
        Err(StorageError::PreconditionFailed { .. })
    ));
    sqlx::query("UPDATE tasks SET status='needs_human_check' WHERE id='child'")
        .execute(&pool)
        .await
        .unwrap();

    // An ordinary transition cannot opt into the exception by copying the event name.
    let ordinary = TaskTransition {
        from: TaskStatus::Queued,
        ..request.clone()
    };
    assert!(matches!(
        ledger.commit_transition(ordinary).await,
        Err(StorageError::PreconditionFailed { .. })
    ));
    assert_eq!(status(&pool, "parent").await, "queued");
    ledger.commit_cancellation(request, None).await.unwrap();
    assert_eq!(status(&pool, "parent").await, "needs_human_check");
}

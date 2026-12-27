// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 4 locks, approvals, one-shot tickets and Worktree-state validation.

use async_trait::async_trait;
use octog::adapters::storage::sqlite::approvals::SqliteApprovalRepository;
use octog::adapters::storage::sqlite::ledger::SqliteOperationLedger;
use octog::adapters::storage::sqlite::open;
use octog::adapters::storage::sqlite::resource_locks::SqliteResourceLockRepository;
use octog::contracts::errors::{LockError, StorageError};
use octog::contracts::models::{ApprovalId, AttemptId, OperationId, TaskId, TaskStatus};
use octog::contracts::ports::{
    ApprovalRecord, ApprovalRepository, CreateTaskRequest, OperationExecutionRequest,
    OperationRecord, OperationRepository, ResourceLeaseRequest, ResourceLockRepository, TaskRecord,
    TaskRepository, TaskTransition, WorktreeSnapshot, WorktreeStatePort, WorktreeStateValidator,
    WorktreeValidation,
};
use octog::runtime::approval_control::{ApprovalControl, ApprovalOutcome, SnapshotValidator};
use octog::runtime::resource_lock::{ResourceArbiter, ResourceLockPolicy};
use sqlx::{SqlitePool, migrate};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

async fn pool() -> (SqlitePool, TempDir) {
    let temp = TempDir::new().expect("temporary directory");
    let pool = open(&temp.path().join("octog.db"))
        .await
        .expect("open SQLite");
    migrate!("./migrations")
        .run(&pool)
        .await
        .expect("run migrations");
    (pool, temp)
}

fn attempt_for_task(task: &str) -> String {
    if task == "task" {
        "attempt".to_string()
    } else {
        format!("attempt-{task}")
    }
}

async fn seed_task(pool: &SqlitePool, task: &str, status: TaskStatus) {
    sqlx::query("INSERT OR IGNORE INTO sessions (id, created_at) VALUES ('session', 1)")
        .execute(pool)
        .await
        .expect("seed session");
    sqlx::query("INSERT OR IGNORE INTO tasks (id, status, updated_at) VALUES (?, ?, 1)")
        .bind(task)
        .bind(status.as_str())
        .execute(pool)
        .await
        .expect("seed task");
    sqlx::query(
        "INSERT OR IGNORE INTO attempts (id, task_id, session_id, reason, started_at) \
         VALUES (?, ?, 'session', 'initial', 1)",
    )
    .bind(attempt_for_task(task))
    .bind(task)
    .execute(pool)
    .await
    .expect("seed attempt");
}

fn lock_request(task: &str, keys: &[&str], expires_at: u64) -> ResourceLeaseRequest {
    ResourceLeaseRequest {
        task_id: TaskId::new(task),
        attempt_id: AttemptId::new(attempt_for_task(task)),
        keys: keys.iter().map(|key| (*key).to_string()).collect(),
        now_millis: expires_at.saturating_sub(120_000),
        expires_at_millis: expires_at,
    }
}

#[tokio::test]
async fn a01_conflicting_locks_return_a_domain_conflict() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "task-a", TaskStatus::Running).await;
    seed_task(&pool, "task-b", TaskStatus::Running).await;
    let locks = SqliteResourceLockRepository::new(pool);
    locks
        .acquire_all(lock_request("task-a", &["resource"], 120_000))
        .await
        .expect("first owner");
    let result = locks
        .acquire_all(lock_request("task-b", &["resource"], 120_001))
        .await;
    assert!(matches!(result, Err(LockError::Conflict { ref owner, .. }) if owner == "task-a"));
}

#[tokio::test]
async fn a02_and_a03_batch_acquisition_is_all_or_nothing() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "task-a", TaskStatus::Running).await;
    seed_task(&pool, "task-b", TaskStatus::Running).await;
    let query_pool = pool.clone();
    let locks = SqliteResourceLockRepository::new(pool);
    locks
        .acquire_all(lock_request("task-b", &["b"], 120_000))
        .await
        .expect("task-b owns b");
    let result = locks
        .acquire_all(lock_request("task-a", &["a", "b", "c"], 120_000))
        .await;
    assert!(matches!(result, Err(LockError::Conflict { ref key, .. }) if key == "b"));
    let remaining = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM resource_locks WHERE owner_task_id = 'task-a'",
    )
    .fetch_one(&query_pool)
    .await
    .expect("count locks");
    assert_eq!(remaining, 0);
    let leases = locks
        .acquire_all(lock_request("task-a", &["a", "c"], 120_001))
        .await
        .expect("acquire free locks");
    assert_eq!(leases.len(), 2);
    locks
        .acquire_all(lock_request("task-a", &["a"], 120_002))
        .await
        .expect("same owner is idempotent");
}

#[tokio::test]
async fn a05_renewal_failure_reports_lost_ownership() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "task", TaskStatus::Running).await;
    let locks = SqliteResourceLockRepository::new(pool);
    locks
        .acquire_all(lock_request("task", &["a"], 120_000))
        .await
        .expect("acquire lock");
    locks
        .release_all(&TaskId::new("task"), &AttemptId::new("attempt"))
        .await
        .expect("release");
    assert!(matches!(
        locks.renew_all(lock_request("task", &["a"], 120_001)).await,
        Err(LockError::NotOwner { .. })
    ));
}

#[tokio::test]
async fn a06_expired_locks_are_reclaimable() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "old", TaskStatus::Running).await;
    seed_task(&pool, "new", TaskStatus::Running).await;
    let locks = SqliteResourceLockRepository::new(pool);
    locks
        .acquire_all(lock_request("old", &["a"], 1))
        .await
        .expect("seed expired lock");
    locks
        .acquire_all(ResourceLeaseRequest {
            now_millis: 1000,
            ..lock_request("new", &["a"], 121_000)
        })
        .await
        .expect("expired lock is reclaimed");
}

#[tokio::test]
async fn configured_ttl_controls_expiration_at_the_exact_boundary() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "first", TaskStatus::Running).await;
    seed_task(&pool, "second", TaskStatus::Running).await;
    let owner = TaskId::new("first");
    let contender = TaskId::new("second");
    let first = AttemptId::new(attempt_for_task("first"));
    let second = AttemptId::new(attempt_for_task("second"));
    for ttl in [60_000, 120_000, 240_000] {
        let manager = ResourceArbiter::new(
            SqliteResourceLockRepository::new(pool.clone()),
            ResourceLockPolicy {
                ttl_millis: ttl,
                renewal_interval_millis: 20_000,
            },
        );
        let key = format!("workspace-{ttl}");
        manager
            .acquire(owner.clone(), first.clone(), vec![key.clone()], 1000)
            .await
            .unwrap();
        let expiry = 1000 + ttl;
        assert!(matches!(
            manager
                .acquire(
                    contender.clone(),
                    second.clone(),
                    vec![key.clone()],
                    expiry - 1
                )
                .await,
            Err(LockError::Conflict { .. })
        ));
        assert!(
            manager
                .held_keys(&owner, &first, expiry - 1)
                .await
                .unwrap()
                .contains(&key)
        );
        manager
            .acquire(contender.clone(), second.clone(), vec![key.clone()], expiry)
            .await
            .expect("available at expiry");
        assert!(
            manager
                .held_keys(&contender, &second, expiry)
                .await
                .unwrap()
                .contains(&key)
        );
    }
}

#[tokio::test]
async fn invalid_lease_times_do_not_displace_an_existing_owner() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "owner", TaskStatus::Running).await;
    seed_task(&pool, "other", TaskStatus::Running).await;
    let locks = SqliteResourceLockRepository::new(pool);
    locks
        .acquire_all(lock_request("owner", &["key"], 1000))
        .await
        .unwrap();
    for (now, expires) in [(1000, 1000), (1001, 1000), (0, u64::MAX)] {
        assert_eq!(
            locks
                .renew_all(ResourceLeaseRequest {
                    now_millis: now,
                    ..lock_request("owner", &["key"], expires)
                })
                .await,
            Err(LockError::InvalidLeaseTime)
        );
        assert_eq!(
            locks
                .acquire_all(ResourceLeaseRequest {
                    now_millis: now,
                    ..lock_request("other", &["key"], expires)
                })
                .await,
            Err(LockError::InvalidLeaseTime)
        );
    }
    let retained = locks.active_leases().await.unwrap();
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].owner_task_id, "owner");
    assert_eq!(retained[0].owner_attempt_id, "attempt-owner");
    assert_eq!(retained[0].expires_at_millis, 1000);
}

struct InMemoryTasks {
    transitions: Mutex<Vec<TaskTransition>>,
}

impl InMemoryTasks {
    fn new() -> Self {
        Self {
            transitions: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl TaskRepository for InMemoryTasks {
    async fn create(
        &self,
        _task: CreateTaskRequest,
    ) -> Result<TaskRecord, octog::contracts::errors::StorageError> {
        unimplemented!("create is not used by these lock tests")
    }

    async fn get(
        &self,
        _task_id: &TaskId,
    ) -> Result<TaskRecord, octog::contracts::errors::StorageError> {
        unimplemented!("get is not used by these lock tests")
    }

    async fn list(&self) -> Result<Vec<TaskRecord>, octog::contracts::errors::StorageError> {
        unimplemented!("list is not used by these lock tests")
    }

    async fn commit_transition(
        &self,
        transition: TaskTransition,
    ) -> Result<
        octog::contracts::ports::CommittedTaskTransition,
        octog::contracts::errors::StorageError,
    > {
        self.transitions
            .lock()
            .expect("task transitions")
            .push(transition);
        Ok(octog::contracts::ports::CommittedTaskTransition { event_seq: 1 })
    }
}

#[derive(Clone)]
struct StaticWorktree {
    snapshot: WorktreeSnapshot,
}

#[async_trait]
impl WorktreeStatePort for StaticWorktree {
    async fn snapshot(
        &self,
        _workdir: String,
    ) -> Result<WorktreeSnapshot, octog::contracts::errors::StorageError> {
        Ok(self.snapshot.clone())
    }
}

fn execution_request(ticket_id: &str, now_millis: u64) -> OperationExecutionRequest {
    OperationExecutionRequest {
        operation: OperationRecord {
            operation_id: OperationId::new("operation"),
            task_id: TaskId::new("task"),
            attempt_id: AttemptId::new("attempt"),
            tool_name: "write_file".to_string(),
            args_hash: "args-hash".to_string(),
            status: "Pending".to_string(),
            result_json: None,
            created_at_millis: now_millis,
            claimed_at_millis: None,
            completed_at_millis: None,
        },
        idempotency_key: None,
        ticket_id: ticket_id.to_string(),
        approval_id: ApprovalId::new("approval"),
        session_id: "session".to_string(),
        workdir: ".".to_string(),
        snapshot_hash: "snapshot-hash".to_string(),
        allow_network: false,
        event_kind: "OperationExecuting".to_string(),
        event_payload: "{}".to_string(),
        outbox_event_id: None,
        outbox_topic: None,
        timestamp_millis: now_millis,
    }
}

#[tokio::test]
async fn a09_approved_tasks_return_to_the_scheduler_queue() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "task", TaskStatus::Running).await;
    let approvals = SqliteApprovalRepository::new(pool.clone());
    approvals
        .create(ApprovalRecord {
            approval_id: ApprovalId::new("approval"),
            task_id: TaskId::new("task"),
            attempt_id: AttemptId::new("attempt"),
            status: "requested".to_string(),
            worktree_head: "head".to_string(),
            snapshot_hash: "snapshot-hash".to_string(),
            created_at_millis: 1,
            deadline_at_millis: None,
        })
        .await
        .expect("create approval");
    let gate = ApprovalControl::new(
        approvals,
        InMemoryTasks::new(),
        Arc::new(Mutex::new(
            octog::kernel::scoped_token::ScopedTokenManager::new(),
        )),
    );
    let outcome = gate
        .decide(
            &TaskId::new("task"),
            &ApprovalId::new("approval"),
            true,
            2,
            CancellationToken::new(),
        )
        .await
        .expect("approve");
    assert_eq!(outcome, ApprovalOutcome::Granted);
}

#[tokio::test]
async fn a07_ask_human_commits_task_approval_revocation_locks_event_and_outbox_atomically() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "task", TaskStatus::Running).await;
    let locks = SqliteResourceLockRepository::new(pool.clone());
    locks
        .acquire_all(lock_request("task", &["a", "b"], 120_000))
        .await
        .expect("acquire locks");
    let approvals = SqliteApprovalRepository::new(pool.clone());
    approvals
        .enter_waiting(
            ApprovalRecord {
                approval_id: ApprovalId::new("approval"),
                task_id: TaskId::new("task"),
                attempt_id: AttemptId::new("attempt"),
                status: "requested".to_string(),
                worktree_head: "head".to_string(),
                snapshot_hash: "snapshot-hash".to_string(),
                created_at_millis: 2,
                deadline_at_millis: None,
            },
            vec![
                "octog_scoped_0000000000000000000000000000000000000000000000000000000000000000"
                    .to_string(),
            ],
            2,
        )
        .await
        .expect("enter waiting");
    let task_status = sqlx::query_scalar::<_, String>("SELECT status FROM tasks WHERE id = 'task'")
        .fetch_one(&pool)
        .await
        .expect("task status");
    assert_eq!(task_status, TaskStatus::WaitingApproval.as_str());
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM resource_locks WHERE owner_task_id = 'task'"
        )
        .fetch_one(&pool)
        .await
        .expect("lock count"),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM approvals WHERE id = 'approval'")
            .fetch_one(&pool)
            .await
            .expect("approval count"),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM engine_configs WHERE id LIKE 'octog_scoped_%'"
        )
        .fetch_one(&pool)
        .await
        .expect("revocation count"),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM task_events WHERE kind = 'approval_requested'"
        )
        .fetch_one(&pool)
        .await
        .expect("event count"),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM outbox WHERE event_id = 'approval-requested-approval'"
        )
        .fetch_one(&pool)
        .await
        .expect("outbox count"),
        1
    );
}

#[tokio::test]
async fn a08_duplicate_approval_rolls_back_the_whole_ask_human_transaction() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "task", TaskStatus::Running).await;
    let locks = SqliteResourceLockRepository::new(pool.clone());
    locks
        .acquire_all(lock_request("task", &["a"], 120_000))
        .await
        .expect("acquire locks");
    let approvals = SqliteApprovalRepository::new(pool.clone());
    let record = ApprovalRecord {
        approval_id: ApprovalId::new("approval"),
        task_id: TaskId::new("task"),
        attempt_id: AttemptId::new("attempt"),
        status: "requested".to_string(),
        worktree_head: "head".to_string(),
        snapshot_hash: "snapshot-hash".to_string(),
        created_at_millis: 2,
        deadline_at_millis: None,
    };
    approvals
        .enter_waiting(record.clone(), Vec::new(), 2)
        .await
        .expect("first request");
    sqlx::query("UPDATE tasks SET status = 'running', updated_at = 3 WHERE id = 'task'")
        .execute(&pool)
        .await
        .expect("reset task");
    locks
        .acquire_all(lock_request("task", &["a"], 120_001))
        .await
        .expect("reacquire lock");
    let result = approvals.enter_waiting(record, Vec::new(), 4).await;
    assert!(result.is_err());
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT status FROM tasks WHERE id = 'task'")
            .fetch_one(&pool)
            .await
            .expect("task status"),
        TaskStatus::Running.as_str()
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM resource_locks WHERE owner_task_id = 'task'"
        )
        .fetch_one(&pool)
        .await
        .expect("lock count"),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM task_events")
            .fetch_one(&pool)
            .await
            .expect("event count"),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM outbox")
            .fetch_one(&pool)
            .await
            .expect("outbox count"),
        1
    );
}

#[tokio::test]
async fn a11_cancelled_wait_releases_nothing_and_returns_a_cancellation_marker() {
    let (pool, _temp) = pool().await;
    let locks = SqliteResourceLockRepository::new(pool);
    let manager = ResourceArbiter::new(locks, ResourceLockPolicy::default());
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let result = manager
        .acquire_with_wait(
            TaskId::new("task"),
            AttemptId::new("attempt"),
            vec!["resource".to_string()],
            0,
            60_000,
            cancellation,
        )
        .await;
    assert!(matches!(result, Err(LockError::Cancelled { .. })));
}

#[tokio::test]
async fn a12_head_and_snapshot_drift_require_human_check() {
    let validator = SnapshotValidator::new(StaticWorktree {
        snapshot: WorktreeSnapshot {
            head: "current".to_string(),
            state_hash: "current-state".to_string(),
            clean: true,
        },
    });
    let mismatch = validator
        .validate(
            &WorktreeSnapshot {
                head: "base".to_string(),
                state_hash: "base-state".to_string(),
                clean: true,
            },
            ".".to_string(),
        )
        .await
        .expect("validate drift");
    assert_eq!(mismatch, WorktreeValidation::Mismatch);
    let match_result = validator
        .validate(
            &WorktreeSnapshot {
                head: "current".to_string(),
                state_hash: "current-state".to_string(),
                clean: true,
            },
            ".".to_string(),
        )
        .await
        .expect("validate match");
    assert_eq!(match_result, WorktreeValidation::Match);
}

#[tokio::test]
async fn a14_issues_consumes_and_rejects_replayed_tickets_through_the_fused_transaction() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "task", TaskStatus::Running).await;
    sqlx::query(
        "INSERT INTO approvals
         (id, task_id, attempt_id, status, worktree_head, snapshot_hash, created_at)
         VALUES ('approval', 'task', 'attempt', 'approved', 'head', 'snapshot-hash', 1)",
    )
    .execute(&pool)
    .await
    .expect("seed approval");
    let operations = SqliteOperationLedger::new(pool.clone());
    operations
        .begin_execution(execution_request("valid", 10_000))
        .await
        .expect("consume through the fused transaction");
    let issued = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM sandbox_tickets WHERE id = 'valid' AND consumed_at = 10000 \
         AND binding_version = 1 AND tool_name = 'write_file'",
    )
    .fetch_one(&pool)
    .await
    .expect("issued ticket");
    assert_eq!(
        issued, 1,
        "the ticket is issued and consumed in the same transaction"
    );
    assert!(matches!(
        operations
            .begin_execution(execution_request("valid", 10_001))
            .await,
        Err(StorageError::Conflict { .. })
    ));
}

#[tokio::test]
async fn a16_100_tasks_compete_for_10_resources_without_partial_leases() {
    let (pool, _temp) = pool().await;
    for task_index in 0..100 {
        seed_task(&pool, &format!("task-{task_index}"), TaskStatus::Running).await;
    }
    let query_pool = pool.clone();
    let locks = Arc::new(SqliteResourceLockRepository::new(pool));
    let mut handles = Vec::new();
    for task_index in 0..100 {
        let locks = locks.clone();
        handles.push(tokio::spawn(async move {
            let task_id = TaskId::new(format!("task-{task_index}"));
            let key = format!("resource-{}", task_index % 10);
            for _ in 0..3 {
                if locks
                    .acquire_all(lock_request(task_id.as_str(), &[&key], 120_000))
                    .await
                    .is_ok()
                {
                    let held = locks
                        .release_all(
                            &task_id,
                            &AttemptId::new(attempt_for_task(task_id.as_str())),
                        )
                        .await
                        .expect("release locks");
                    assert_eq!(held, 1);
                    return;
                }
            }
        }));
    }
    for handle in handles {
        handle.await.expect("task join");
    }
    let remaining = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM resource_locks")
        .fetch_one(&query_pool)
        .await
        .expect("count locks");
    assert_eq!(remaining, 0);
}

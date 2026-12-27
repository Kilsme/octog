// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 18 approval suspension and fail-closed resume (spec §10, §17.18).
//!
//! Failure injection is deterministic: tests seed the exact persisted state each failure point
//! leaves behind, inject a failing Task ledger, or drive concurrent callers against one ticket
//! id, and never sleep.

use async_trait::async_trait;
use octog::adapters::storage::sqlite::approvals::SqliteApprovalRepository;
use octog::adapters::storage::sqlite::ledger::{SqliteOperationLedger, SqliteTaskLedger};
use octog::adapters::storage::sqlite::open;
use octog::adapters::storage::sqlite::resource_locks::SqliteResourceLockRepository;
use octog::contracts::errors::{ApprovalError, LockError, StorageError};
use octog::contracts::models::{ApprovalId, AttemptId, OperationId, TaskId, TaskStatus};
use octog::contracts::ports::{
    ApprovalDecision, ApprovalRecord, ApprovalRepository, CommittedTaskTransition,
    CreateTaskRequest, OperationCompletion, OperationExecutionRequest, OperationRecord,
    OperationRepository, ResourceLease, ResourceLeaseRequest, ResourceLeaseStatus,
    ResourceLockRepository, TICKET_TTL_MILLIS, TaskRecord, TaskRepository, TaskTransition,
    WorktreeSnapshot, WorktreeStatePort,
};
use octog::kernel::scoped_token::ScopedTokenManager;
use octog::runtime::approval_control::{
    ApprovalControl, ApprovalOutcome, ApprovalRequest, ApprovalResume, ResumeOutcome,
    ResumeRequest, SnapshotValidator,
};
use octog::runtime::resource_lock::{ResourceArbiter, ResourceLockPolicy};
use sqlx::{SqlitePool, migrate};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const NOW: u64 = 10_000;
const KEYS: [&str; 1] = ["worktree"];

fn snapshot() -> WorktreeSnapshot {
    WorktreeSnapshot {
        head: "head".to_string(),
        state_hash: "snapshot-hash".to_string(),
        clean: true,
    }
}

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
    sqlx::query("INSERT INTO tasks (id, status, updated_at) VALUES (?, ?, 1)")
        .bind(task)
        .bind(status.as_str())
        .execute(pool)
        .await
        .expect("seed task");
    sqlx::query(
        "INSERT INTO attempts (id, task_id, session_id, reason, started_at) \
         VALUES (?, ?, 'session', 'initial', 1)",
    )
    .bind(attempt_for_task(task))
    .bind(task)
    .execute(pool)
    .await
    .expect("seed attempt");
}

async fn seed_approval(pool: &SqlitePool, task: &str, status: &str) {
    sqlx::query(
        "INSERT INTO approvals
         (id, task_id, attempt_id, status, worktree_head, snapshot_hash, created_at)
         VALUES ('approval', ?, 'attempt', ?, 'head', 'snapshot-hash', 1)",
    )
    .bind(task)
    .bind(status)
    .execute(pool)
    .await
    .expect("seed approval");
}

/// Seeds the scheduler-side state a granted Task has when the resume entry is invoked.
async fn seed_resumable(pool: &SqlitePool) {
    seed_task(pool, "task", TaskStatus::Running).await;
    sqlx::query(
        "INSERT INTO attempts (id, task_id, session_id, reason, started_at) \
         VALUES ('attempt-retry', 'task', 'session', 'retry', 2)",
    )
    .execute(pool)
    .await
    .expect("seed second attempt");
    seed_approval(pool, "task", "approved").await;
}

fn lock_request(task: &str, keys: &[&str], expires_at: u64) -> ResourceLeaseRequest {
    lock_request_for_attempt(task, &attempt_for_task(task), keys, expires_at)
}

fn lock_request_for_attempt(
    task: &str,
    attempt: &str,
    keys: &[&str],
    expires_at: u64,
) -> ResourceLeaseRequest {
    ResourceLeaseRequest {
        task_id: TaskId::new(task),
        attempt_id: AttemptId::new(attempt),
        keys: keys.iter().map(|key| (*key).to_string()).collect(),
        now_millis: expires_at.saturating_sub(120_000),
        expires_at_millis: expires_at,
    }
}

fn record() -> ApprovalRecord {
    ApprovalRecord {
        approval_id: ApprovalId::new("approval"),
        task_id: TaskId::new("task"),
        attempt_id: AttemptId::new("attempt"),
        status: "requested".to_string(),
        worktree_head: snapshot().head,
        snapshot_hash: "snapshot-hash".to_string(),
        created_at_millis: 1,
        deadline_at_millis: None,
    }
}

fn execution_request(ticket_id: &str, now: u64) -> OperationExecutionRequest {
    OperationExecutionRequest {
        operation: OperationRecord {
            operation_id: OperationId::new("operation"),
            task_id: TaskId::new("task"),
            attempt_id: AttemptId::new("attempt"),
            tool_name: "write_file".to_string(),
            args_hash: "args-hash".to_string(),
            status: "Pending".to_string(),
            result_json: None,
            created_at_millis: now,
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
        outbox_event_id: Some("operation-outbox".to_string()),
        outbox_topic: Some("operations".to_string()),
        timestamp_millis: now,
    }
}

async fn count(pool: &SqlitePool, sql: &'static str) -> i64 {
    sqlx::query_scalar::<_, i64>(sql)
        .fetch_one(pool)
        .await
        .expect("count rows")
}

/// `[approvals, task_events, outbox, engine_configs, resource_locks]`.
async fn side_write_counts(pool: &SqlitePool) -> [i64; 5] {
    [
        count(pool, "SELECT COUNT(*) FROM approvals").await,
        count(pool, "SELECT COUNT(*) FROM task_events").await,
        count(pool, "SELECT COUNT(*) FROM outbox").await,
        count(pool, "SELECT COUNT(*) FROM engine_configs").await,
        count(pool, "SELECT COUNT(*) FROM resource_locks").await,
    ]
}

async fn task_status(pool: &SqlitePool, task: &str) -> String {
    sqlx::query_scalar::<_, String>("SELECT status FROM tasks WHERE id = ?")
        .bind(task)
        .fetch_one(pool)
        .await
        .expect("task status")
}

async fn task_locks(pool: &SqlitePool, task: &str) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM resource_locks WHERE owner_task_id = ?")
        .bind(task)
        .fetch_one(pool)
        .await
        .expect("lock count")
}

/// `(expires_at, binding_version, consumed_at, tool_name, allow_network)`.
async fn ticket_row(pool: &SqlitePool, id: &str) -> Option<(i64, i64, Option<i64>, String, i64)> {
    sqlx::query_as::<_, (i64, i64, Option<i64>, String, i64)>(
        "SELECT expires_at, binding_version, consumed_at, tool_name, allow_network \
         FROM sandbox_tickets WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .expect("ticket row")
}

fn tokens() -> Arc<Mutex<ScopedTokenManager>> {
    Arc::new(Mutex::new(ScopedTokenManager::new()))
}

/// The process-wide guard registry is keyed by Task id and every test uses `"task"`, so tests
/// that park a resume on the guard while another one runs are serialized against each other.
static CONCURRENT_RESUME_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Bounded barrier wait: unserialized callers arrive together and pass at once; a serialized
/// second caller cannot arrive, so the first one continues alone after the bound.
async fn bounded_barrier_wait(barrier: &tokio::sync::Barrier) {
    let _ = tokio::time::timeout(RACING_READ_BOUND, barrier.wait()).await;
}

const RACING_READ_BOUND: Duration = Duration::from_millis(250);

/// Approval repository double that holds every caller at the approval read and again after
/// `mark_decided` until the expected number arrived, so unserialized `decide` calls overlap.
struct BarrierApprovals {
    inner: SqliteApprovalRepository,
    readers: Arc<tokio::sync::Barrier>,
    decided: Arc<tokio::sync::Barrier>,
}

#[async_trait]
impl ApprovalRepository for BarrierApprovals {
    async fn create(&self, approval: ApprovalRecord) -> Result<(), StorageError> {
        self.inner.create(approval).await
    }

    async fn enter_waiting(
        &self,
        approval: ApprovalRecord,
        revoked_tokens: Vec<String>,
        timestamp_millis: u64,
    ) -> Result<(), StorageError> {
        self.inner
            .enter_waiting(approval, revoked_tokens, timestamp_millis)
            .await
    }

    async fn expire_overdue(&self, now_millis: u64) -> Result<Vec<ApprovalId>, StorageError> {
        self.inner.expire_overdue(now_millis).await
    }

    async fn get(&self, approval_id: &ApprovalId) -> Result<ApprovalRecord, ApprovalError> {
        let approval = self.inner.get(approval_id).await;
        self.readers.wait().await;
        approval
    }

    async fn mark_decided(
        &self,
        approval_id: &ApprovalId,
        task_id: &TaskId,
        granted: bool,
    ) -> Result<ApprovalDecision, StorageError> {
        let decision = self.inner.mark_decided(approval_id, task_id, granted).await;
        bounded_barrier_wait(&self.decided).await;
        decision
    }
}

/// Task ledger double that releases `get` once the expected number of callers have read the
/// Task, so unserialized `decide` calls provably overlap between the read and the transition.
/// The wait is bounded: a serialized second caller cannot arrive, so the first one continues
/// alone after the bound; unserialized callers arrive together and never reach the bound.
struct RacingTasks {
    inner: SqliteTaskLedger,
    readers: Arc<tokio::sync::Barrier>,
}

#[async_trait]
impl TaskRepository for RacingTasks {
    async fn create(&self, task: CreateTaskRequest) -> Result<TaskRecord, StorageError> {
        self.inner.create(task).await
    }

    async fn get(&self, task_id: &TaskId) -> Result<TaskRecord, StorageError> {
        let task = self.inner.get(task_id).await;
        bounded_barrier_wait(&self.readers).await;
        task
    }

    async fn list(&self) -> Result<Vec<TaskRecord>, StorageError> {
        self.inner.list().await
    }

    async fn commit_transition(
        &self,
        transition: TaskTransition,
    ) -> Result<CommittedTaskTransition, StorageError> {
        self.inner.commit_transition(transition).await
    }
}

type RacingGate = ApprovalControl<BarrierApprovals, RacingTasks>;

fn racing_gate(pool: &SqlitePool) -> RacingGate {
    ApprovalControl::new(
        BarrierApprovals {
            inner: SqliteApprovalRepository::new(pool.clone()),
            readers: Arc::new(tokio::sync::Barrier::new(2)),
            decided: Arc::new(tokio::sync::Barrier::new(2)),
        },
        RacingTasks {
            inner: SqliteTaskLedger::new(pool.clone()),
            readers: Arc::new(tokio::sync::Barrier::new(2)),
        },
        tokens(),
    )
}

/// Runs one `decide` on a spawned task so callers can race decisions.
async fn spawn_decide(
    gate: Arc<RacingGate>,
    granted: bool,
) -> Result<ApprovalOutcome, ApprovalError> {
    tokio::spawn(async move {
        gate.decide(
            &TaskId::new(DECIDE_TASK),
            &ApprovalId::new("approval"),
            granted,
            3,
            CancellationToken::new(),
        )
        .await
    })
    .await
    .expect("join decide")
}

/// Spawns a resume and returns once its first poll has completed, on the current-thread runtime
/// (every test here uses the default `#[tokio::test]` flavor). The spawned task first sends on
/// `entered` (synchronous: it only queues the test task's waker) and then, inside the same
/// poll, runs synchronously into `resume` up to its first await point, the per-Task guard wait
/// (`resume` awaits nothing before `lock_owned()`), where it parks while another caller holds
/// the guard. Polls are not interleaved on one thread, so when the scheduler resumes the test
/// task after `entered`, the resume is parked on the guard.
async fn spawn_resume_parked_on_guard<F>(resume: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let handle = tokio::spawn(async move {
        let _ = entered_tx.send(());
        resume.await
    });
    tokio::time::timeout(Duration::from_secs(5), entered_rx)
        .await
        .expect("the spawned resume must start")
        .expect("the spawned resume must not be dropped before it starts");
    handle
}

/// Worktree Port whose observation is fixed by the test, or fails like an unavailable host.
#[derive(Clone)]
struct FixedWorktree {
    snapshot: Option<WorktreeSnapshot>,
}

#[async_trait]
impl WorktreeStatePort for FixedWorktree {
    async fn snapshot(&self, _workdir: String) -> Result<WorktreeSnapshot, StorageError> {
        self.snapshot.clone().ok_or(StorageError::Unavailable {
            reason: "git unavailable".to_string(),
        })
    }
}

/// Task ledger double whose transition commit can be made to fail on demand.
struct FlakyTasks {
    inner: SqliteTaskLedger,
    fail_commit: bool,
}

#[async_trait]
impl TaskRepository for FlakyTasks {
    async fn create(&self, task: CreateTaskRequest) -> Result<TaskRecord, StorageError> {
        self.inner.create(task).await
    }

    async fn get(&self, task_id: &TaskId) -> Result<TaskRecord, StorageError> {
        self.inner.get(task_id).await
    }

    async fn list(&self) -> Result<Vec<TaskRecord>, StorageError> {
        self.inner.list().await
    }

    async fn commit_transition(
        &self,
        transition: TaskTransition,
    ) -> Result<CommittedTaskTransition, StorageError> {
        if self.fail_commit {
            return Err(StorageError::Unavailable {
                reason: "injected transition failure".to_string(),
            });
        }
        self.inner.commit_transition(transition).await
    }
}

type Stack = ApprovalResume<
    SqliteApprovalRepository,
    FlakyTasks,
    SqliteResourceLockRepository,
    SnapshotValidator<FixedWorktree>,
    SqliteOperationLedger,
>;

fn stack(pool: &SqlitePool, snapshot: Option<WorktreeSnapshot>, fail_commit: bool) -> Stack {
    ApprovalResume::new(
        SqliteApprovalRepository::new(pool.clone()),
        FlakyTasks {
            inner: SqliteTaskLedger::new(pool.clone()),
            fail_commit,
        },
        ResourceArbiter::new(
            SqliteResourceLockRepository::new(pool.clone()),
            ResourceLockPolicy::default(),
        ),
        SnapshotValidator::new(FixedWorktree { snapshot }),
        SqliteOperationLedger::new(pool.clone()),
        tokens(),
    )
}

fn resume_request(
    execution: OperationExecutionRequest,
    cancellation: CancellationToken,
) -> ResumeRequest {
    ResumeRequest {
        approval_id: ApprovalId::new("approval"),
        resource_keys: KEYS.iter().map(|key| (*key).to_string()).collect(),
        expected_snapshot: snapshot(),
        workdir: ".".to_string(),
        lock_wait_timeout_millis: 0,
        execution,
        cancellation,
    }
}

#[tokio::test]
async fn a01_running_task_enters_waiting_with_approval_revocation_locks_event_and_outbox() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "task", TaskStatus::Running).await;
    SqliteResourceLockRepository::new(pool.clone())
        .acquire_all(lock_request_for_attempt(
            "task",
            "attempt",
            &["a", "b"],
            120_000,
        ))
        .await
        .expect("acquire locks");
    let gate = ApprovalControl::new(
        SqliteApprovalRepository::new(pool.clone()),
        SqliteTaskLedger::new(pool.clone()),
        tokens(),
    );
    gate.request(ApprovalRequest {
        task_id: TaskId::new("task"),
        attempt_id: AttemptId::new("attempt"),
        approval_id: ApprovalId::new("approval"),
        worktree_head: snapshot().head,
        snapshot_hash: "snapshot-hash".to_string(),
        now_millis: 2,
        revoked_tokens: vec!["octog_scoped_revoked".to_string()],
    })
    .await
    .expect("enter waiting");
    assert_eq!(task_status(&pool, "task").await, "waiting_approval");
    assert_eq!(side_write_counts(&pool).await, [1, 1, 1, 1, 0]);
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM task_events WHERE kind = 'approval_requested'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM outbox WHERE event_id = 'approval-requested-approval'"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn a02_non_running_task_rejects_enter_waiting_and_rolls_back_every_side_write() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "task", TaskStatus::Queued).await;
    SqliteResourceLockRepository::new(pool.clone())
        .acquire_all(lock_request("task", &["a"], 120_000))
        .await
        .expect("acquire lock");
    let before = [0, 0, 0, 0, 1];
    assert_eq!(side_write_counts(&pool).await, before);

    let result = SqliteApprovalRepository::new(pool.clone())
        .enter_waiting(record(), vec!["octog_scoped_revoked".to_string()], 3)
        .await;
    assert!(
        matches!(
            result,
            Err(StorageError::Conflict { ref resource }) if resource.contains("transition from running")
        ),
        "a non-Running Task must reject enter_waiting, got {result:?}"
    );
    assert_eq!(task_status(&pool, "task").await, "queued");
    assert_eq!(side_write_counts(&pool).await, before);
}

#[tokio::test]
async fn a02_missing_task_rejects_enter_waiting_without_side_writes() {
    let (pool, _temp) = pool().await;
    let result = SqliteApprovalRepository::new(pool.clone())
        .enter_waiting(record(), Vec::new(), 3)
        .await;
    assert!(
        matches!(result, Err(StorageError::NotFound { ref entity, .. }) if entity == "task"),
        "a missing Task must be reported as such, got {result:?}"
    );
    assert_eq!(side_write_counts(&pool).await, [0, 0, 0, 0, 0]);
}

#[tokio::test]
async fn a03_grant_then_resume_relocks_validates_worktree_and_issues_and_consumes_in_one_tx() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "task", TaskStatus::Running).await;
    let gate = ApprovalControl::new(
        SqliteApprovalRepository::new(pool.clone()),
        SqliteTaskLedger::new(pool.clone()),
        tokens(),
    );
    gate.request(ApprovalRequest {
        task_id: TaskId::new("task"),
        attempt_id: AttemptId::new("attempt"),
        approval_id: ApprovalId::new("approval"),
        worktree_head: snapshot().head,
        snapshot_hash: "snapshot-hash".to_string(),
        now_millis: 2,
        revoked_tokens: Vec::new(),
    })
    .await
    .expect("enter waiting");
    assert_eq!(
        gate.decide(
            &TaskId::new("task"),
            &ApprovalId::new("approval"),
            true,
            3,
            CancellationToken::new()
        )
        .await
        .expect("grant"),
        ApprovalOutcome::Granted
    );
    assert_eq!(task_status(&pool, "task").await, "queued");
    assert_eq!(
        ticket_row(&pool, "ticket").await,
        None,
        "no ticket before the call"
    );

    // Only the scheduler may move Queued -> Running; the resume entry then runs on the Task.
    SqliteTaskLedger::new(pool.clone())
        .commit_transition(TaskTransition {
            task_id: TaskId::new("task"),
            from: TaskStatus::Queued,
            to: TaskStatus::Running,
            event_kind: "scheduled".to_string(),
            event_payload: "{}".to_string(),
            outbox_event_id: "scheduled-task".to_string(),
            outbox_topic: "task.lifecycle".to_string(),
            timestamp_millis: 4,
        })
        .await
        .expect("schedule");
    let outcome = stack(&pool, Some(snapshot()), false)
        .resume(resume_request(
            execution_request("ticket", NOW),
            CancellationToken::new(),
        ))
        .await
        .expect("resume");
    assert_eq!(outcome, ResumeOutcome::Executing);
    assert_eq!(task_locks(&pool, "task").await, 1);
    assert_eq!(task_status(&pool, "task").await, "running");
    // Issued and consumed in the same transaction, with the full binding persisted.
    let ticket = sqlx::query_as::<
        _,
        (
            String,
            String,
            String,
            String,
            Option<String>,
            String,
            String,
            String,
            String,
            String,
        ),
    >(
        "SELECT id, approval_id, attempt_id, task_id, operation_id, session_id, tool_name, \
                args_hash, workdir, snapshot_hash FROM sandbox_tickets",
    )
    .fetch_one(&pool)
    .await
    .expect("ticket");
    assert_eq!(
        ticket,
        (
            "ticket".to_string(),
            "approval".to_string(),
            "attempt".to_string(),
            "task".to_string(),
            Some("operation".to_string()),
            "session".to_string(),
            "write_file".to_string(),
            "args-hash".to_string(),
            ".".to_string(),
            "snapshot-hash".to_string(),
        )
    );
    assert_eq!(
        ticket_row(&pool, "ticket").await,
        Some((
            (NOW + TICKET_TTL_MILLIS) as i64,
            1,
            Some(NOW as i64),
            "write_file".to_string(),
            0
        ))
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT status FROM operations WHERE id = 'operation'")
            .fetch_one(&pool)
            .await
            .expect("operation status"),
        "Executing"
    );
}

#[tokio::test]
async fn a04_binding_drift_against_the_persisted_approval_is_rejected_without_a_ticket() {
    let (pool, _temp) = pool().await;
    seed_resumable(&pool).await;
    let operations = SqliteOperationLedger::new(pool.clone());

    let mut other_task = execution_request("ticket", NOW);
    other_task.operation.task_id = TaskId::new("other");
    assert!(matches!(
        operations.begin_execution(other_task).await,
        Err(StorageError::PreconditionFailed { ref reason }) if reason.contains("not Running")
    ));

    let mut other_attempt = execution_request("ticket", NOW);
    other_attempt.operation.attempt_id = AttemptId::new("attempt-retry");
    assert!(matches!(
        operations.begin_execution(other_attempt).await,
        Err(StorageError::PreconditionFailed { ref reason }) if reason.contains("does not belong")
    ));

    let mut other_approval = execution_request("ticket", NOW);
    other_approval.approval_id = ApprovalId::new("missing-approval");
    assert!(matches!(
        operations.begin_execution(other_approval).await,
        Err(StorageError::NotFound { ref entity, .. }) if entity == "approval"
    ));

    let mut other_snapshot = execution_request("ticket", NOW);
    other_snapshot.snapshot_hash = "other-snapshot".to_string();
    assert!(matches!(
        operations.begin_execution(other_snapshot).await,
        Err(StorageError::PreconditionFailed { ref reason }) if reason.contains("snapshot")
    ));

    let mut other_session = execution_request("ticket", NOW);
    other_session.session_id = "other-session".to_string();
    assert!(matches!(
        operations.begin_execution(other_session).await,
        Err(StorageError::PreconditionFailed { ref reason }) if reason.contains("session")
    ));

    sqlx::query("UPDATE approvals SET status = 'requested' WHERE id = 'approval'")
        .execute(&pool)
        .await
        .expect("undo decision");
    assert!(matches!(
        operations.begin_execution(execution_request("ticket", NOW)).await,
        Err(StorageError::PreconditionFailed { ref reason }) if reason.contains("not approved")
    ));

    assert_eq!(
        ticket_row(&pool, "ticket").await,
        None,
        "no ticket was issued"
    );
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM operations").await, 0);
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM task_events").await, 0);
}

#[tokio::test]
async fn a04_resume_rejects_snapshot_or_workdir_mismatch_before_taking_locks() {
    let (pool, _temp) = pool().await;
    seed_resumable(&pool).await;
    let mut wrong_workdir =
        resume_request(execution_request("ticket", NOW), CancellationToken::new());
    wrong_workdir.workdir = "/elsewhere".to_string();
    assert!(matches!(
        stack(&pool, Some(snapshot()), false)
            .resume(wrong_workdir)
            .await,
        Err(ApprovalError::HashMismatch { .. })
    ));
    let mut wrong_snapshot =
        resume_request(execution_request("ticket", NOW), CancellationToken::new());
    wrong_snapshot.expected_snapshot = WorktreeSnapshot {
        head: "head".to_string(),
        state_hash: "caller-invented".to_string(),
        clean: true,
    };
    assert!(matches!(
        stack(&pool, Some(snapshot()), false)
            .resume(wrong_snapshot)
            .await,
        Err(ApprovalError::HashMismatch { .. })
    ));
    let mut wrong_head = resume_request(execution_request("ticket", NOW), CancellationToken::new());
    wrong_head.expected_snapshot.head = "other-head".to_string();
    assert!(matches!(
        stack(&pool, Some(snapshot()), false)
            .resume(wrong_head)
            .await,
        Err(ApprovalError::HashMismatch { .. })
    ));
    assert_eq!(task_locks(&pool, "task").await, 0, "no lock was taken");
    assert_eq!(ticket_row(&pool, "ticket").await, None);
}

#[tokio::test]
async fn a05_head_state_or_unknown_worktree_drift_moves_the_task_to_needs_human_check() {
    let cases: [(Option<WorktreeSnapshot>, &str); 3] = [
        (
            Some(WorktreeSnapshot {
                head: "other-head".to_string(),
                state_hash: "snapshot-hash".to_string(),
                clean: true,
            }),
            "head",
        ),
        (
            Some(WorktreeSnapshot {
                head: "head".to_string(),
                state_hash: "dirty-state".to_string(),
                clean: true,
            }),
            "state",
        ),
        (None, "unknown"),
    ];
    for (observed, label) in cases {
        let (pool, _temp) = pool().await;
        seed_resumable(&pool).await;
        let outcome = stack(&pool, observed, false)
            .resume(resume_request(
                execution_request("ticket", NOW),
                CancellationToken::new(),
            ))
            .await
            .unwrap_or_else(|error| panic!("{label} drift: {error}"));
        assert!(
            matches!(outcome, ResumeOutcome::NeedsHumanCheck { .. }),
            "{label} drift must require human check, got {outcome:?}"
        );
        assert_eq!(
            task_status(&pool, "task").await,
            "needs_human_check",
            "{label}"
        );
        assert_eq!(
            task_locks(&pool, "task").await,
            0,
            "{label}: locks released"
        );
        assert_eq!(
            ticket_row(&pool, "ticket").await,
            None,
            "{label}: no ticket exists"
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM operations").await,
            0,
            "{label}"
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM task_events WHERE kind = 'approval_resume_rejected'"
            )
            .await,
            1,
            "{label}: rejection event"
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM outbox WHERE event_id = 'approval-resume-rejected-approval'"
            )
            .await,
            1,
            "{label}: rejection outbox"
        );
    }
}

#[tokio::test]
async fn a05_failed_drift_commit_releases_locks_and_surfaces_the_storage_error() {
    let (pool, _temp) = pool().await;
    seed_resumable(&pool).await;
    let result = stack(
        &pool,
        Some(WorktreeSnapshot {
            head: "other-head".to_string(),
            state_hash: "snapshot-hash".to_string(),
            clean: true,
        }),
        true,
    )
    .resume(resume_request(
        execution_request("ticket", NOW),
        CancellationToken::new(),
    ))
    .await;
    assert!(
        matches!(
            result,
            Err(ApprovalError::Storage(StorageError::Unavailable { ref reason }))
                if reason == "injected transition failure"
        ),
        "the injected failure must surface, got {result:?}"
    );
    assert_eq!(
        task_locks(&pool, "task").await,
        0,
        "locks must not leak until their TTL"
    );
    assert_eq!(task_status(&pool, "task").await, "running");
    assert_eq!(ticket_row(&pool, "ticket").await, None);
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM operations").await, 0);
}

#[tokio::test]
async fn a06_lock_conflict_and_timeout_do_not_resume_or_issue_a_ticket() {
    let (pool, _temp) = pool().await;
    seed_resumable(&pool).await;
    seed_task(&pool, "other", TaskStatus::Running).await;
    let locks = SqliteResourceLockRepository::new(pool.clone());
    locks
        .acquire_all(lock_request("other", &KEYS, 120_000))
        .await
        .expect("other task holds the worktree");
    let outcome = stack(&pool, Some(snapshot()), false)
        .resume(resume_request(
            execution_request("ticket", NOW),
            CancellationToken::new(),
        ))
        .await
        .expect("lock conflict is a documented outcome");
    assert_eq!(
        outcome,
        ResumeOutcome::LockConflict {
            key: "worktree".to_string(),
            owner: "other".to_string(),
        }
    );

    let mut waiting = resume_request(execution_request("ticket", NOW), CancellationToken::new());
    waiting.lock_wait_timeout_millis = 50;
    let started = std::time::Instant::now();
    let outcome = stack(&pool, Some(snapshot()), false)
        .resume(waiting)
        .await
        .expect("lock timeout is a documented outcome");
    assert_eq!(outcome, ResumeOutcome::LockTimeout { millis: 50 });
    assert!(started.elapsed() < std::time::Duration::from_secs(5));

    assert_eq!(task_locks(&pool, "task").await, 0);
    assert_eq!(
        task_locks(&pool, "other").await,
        1,
        "the holder keeps its lock"
    );
    assert_eq!(task_status(&pool, "task").await, "running");
    assert_eq!(ticket_row(&pool, "ticket").await, None);
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM operations").await, 0);
}

#[tokio::test]
async fn a06_cancellation_before_or_during_resume_has_no_side_effect() {
    let _serialized = CONCURRENT_RESUME_TESTS.lock().await;
    let (pool, _temp) = pool().await;
    seed_resumable(&pool).await;
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let outcome = stack(&pool, Some(snapshot()), false)
        .resume(resume_request(execution_request("ticket", NOW), cancelled))
        .await
        .expect("cancellation is a documented outcome");
    assert_eq!(outcome, ResumeOutcome::Cancelled);

    // Cancelled while waiting for a lock held by another Task.
    seed_task(&pool, "other", TaskStatus::Running).await;
    SqliteResourceLockRepository::new(pool.clone())
        .acquire_all(lock_request("other", &KEYS, 120_000))
        .await
        .expect("other task holds the worktree");
    let during = CancellationToken::new();
    let trigger = during.clone();
    tokio::spawn(async move {
        trigger.cancel();
    });
    let mut waiting = resume_request(execution_request("ticket", NOW), during);
    waiting.lock_wait_timeout_millis = 60_000;
    let outcome = stack(&pool, Some(snapshot()), false)
        .resume(waiting)
        .await
        .expect("cancellation during the wait is a documented outcome");
    assert_eq!(outcome, ResumeOutcome::Cancelled);

    assert_eq!(task_locks(&pool, "task").await, 0);
    assert_eq!(ticket_row(&pool, "ticket").await, None);
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM operations").await, 0);
    assert_eq!(task_status(&pool, "task").await, "running");
}

#[tokio::test]
async fn a06_non_running_task_is_reported_by_status_and_never_resumed() {
    let statuses = [
        TaskStatus::Cancelled,
        TaskStatus::Failed,
        TaskStatus::Completed,
        TaskStatus::Queued,
    ];
    for status in statuses {
        let (pool, _temp) = pool().await;
        seed_task(&pool, "task", status).await;
        seed_approval(&pool, "task", "approved").await;
        let outcome = stack(&pool, Some(snapshot()), false)
            .resume(resume_request(
                execution_request("ticket", NOW),
                CancellationToken::new(),
            ))
            .await
            .expect("terminal task is a documented outcome");
        assert_eq!(outcome, ResumeOutcome::TaskNotRunning { status });
        assert_eq!(task_locks(&pool, "task").await, 0);
        assert_eq!(ticket_row(&pool, "ticket").await, None);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM operations").await, 0);
        assert_eq!(task_status(&pool, "task").await, status.as_str());
    }
}

#[tokio::test]
async fn a07_concurrent_callers_with_one_ticket_id_succeed_exactly_once() {
    let _serialized = CONCURRENT_RESUME_TESTS.lock().await;
    let (pool, _temp) = pool().await;
    seed_resumable(&pool).await;
    let operations = Arc::new(SqliteOperationLedger::new(pool.clone()));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let operations = operations.clone();
        handles.push(tokio::spawn(async move {
            operations
                .begin_execution(execution_request("ticket", NOW))
                .await
                .is_ok()
        }));
    }
    let mut successes = 0;
    for handle in handles {
        if handle.await.expect("join contender") {
            successes += 1;
        }
    }
    assert_eq!(
        successes, 1,
        "exactly one contender may issue and consume the ticket"
    );
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM operations").await, 1);
    assert_eq!(
        ticket_row(&pool, "ticket").await,
        Some((
            (NOW + TICKET_TTL_MILLIS) as i64,
            1,
            Some(NOW as i64),
            "write_file".to_string(),
            0
        ))
    );
}

#[tokio::test]
async fn a08_failure_after_ticket_issuance_rolls_back_the_whole_transaction() {
    let (pool, _temp) = pool().await;
    seed_resumable(&pool).await;
    // A pre-existing operation id makes the Pending insert fail after the ticket INSERT.
    sqlx::query(
        "INSERT INTO operations
         (id, task_id, attempt_id, status, args_hash, tool_name, created_at)
         VALUES ('operation', 'task', 'attempt', 'Succeeded', 'old', 'old', 1)",
    )
    .execute(&pool)
    .await
    .expect("seed conflicting operation");
    let result = SqliteOperationLedger::new(pool.clone())
        .begin_execution(execution_request("ticket", NOW))
        .await;
    assert!(
        matches!(result, Err(StorageError::Conflict { ref resource }) if resource.contains("unique")),
        "the operation insert must fail, got {result:?}"
    );
    assert_eq!(
        ticket_row(&pool, "ticket").await,
        None,
        "ticket rolled back"
    );
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM task_events").await, 0);
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM outbox").await, 0);
}

#[tokio::test]
async fn a09_legacy_ticket_row_with_the_requested_id_is_rejected_and_left_untouched() {
    let (pool, _temp) = pool().await;
    seed_resumable(&pool).await;
    // Row exactly as a pre-Phase-18 database holds it after migration 0009.
    sqlx::query(
        "INSERT INTO sandbox_tickets (id, approval_id, attempt_id, expires_at) \
         VALUES ('ticket', 'approval', 'attempt', 40000)",
    )
    .execute(&pool)
    .await
    .expect("seed legacy ticket");
    let legacy = sqlx::query_as::<_, (String, Option<String>, i64, i64)>(
        "SELECT task_id, operation_id, allow_network, binding_version \
         FROM sandbox_tickets WHERE id = 'ticket'",
    )
    .fetch_one(&pool)
    .await
    .expect("legacy row");
    assert_eq!(
        legacy,
        (String::new(), None, -1, 0),
        "migration must not grant a binding"
    );

    let result = SqliteOperationLedger::new(pool.clone())
        .begin_execution(execution_request("ticket", NOW))
        .await;
    assert!(
        matches!(
            result,
            Err(StorageError::Conflict { ref resource }) if resource.contains("already issued")
        ),
        "a pre-existing ticket row must be rejected, got {result:?}"
    );
    assert_eq!(
        ticket_row(&pool, "ticket").await,
        Some((40_000, 0, None, String::new(), -1)),
        "the legacy row is neither overwritten nor consumed"
    );
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM operations").await, 0);
}

#[tokio::test]
async fn a10_fused_transaction_persists_the_network_decision_and_rejects_empty_bindings() {
    let (pool, _temp) = pool().await;
    seed_resumable(&pool).await;
    let mut networked = execution_request("ticket", NOW);
    networked.allow_network = true;
    SqliteOperationLedger::new(pool.clone())
        .begin_execution(networked)
        .await
        .expect("issue and consume");
    assert_eq!(
        ticket_row(&pool, "ticket").await,
        Some((
            (NOW + TICKET_TTL_MILLIS) as i64,
            1,
            Some(NOW as i64),
            "write_file".to_string(),
            1
        ))
    );

    let mut empty = execution_request("empty", NOW);
    empty.session_id = String::new();
    assert!(matches!(
        SqliteOperationLedger::new(pool.clone())
            .begin_execution(empty)
            .await,
        Err(StorageError::PreconditionFailed { ref reason }) if reason.contains("empty binding")
    ));
    assert_eq!(ticket_row(&pool, "empty").await, None);
}

#[tokio::test]
async fn a11_failures_keep_their_distinct_classes() {
    let (pool, _temp) = pool().await;
    seed_resumable(&pool).await;
    let operations = SqliteOperationLedger::new(pool.clone());
    operations
        .begin_execution(execution_request("ticket", NOW))
        .await
        .expect("consume");
    assert!(matches!(
        operations
            .begin_execution(execution_request("ticket", NOW + 1))
            .await,
        Err(StorageError::Conflict { .. })
    ));
    assert!(
        !matches!(
            operations
                .begin_execution(execution_request("ticket", NOW + 2))
                .await,
            Err(StorageError::NotFound { .. })
        ),
        "a replayed ticket is not a missing record"
    );

    // A closed database is unavailable, never "not found".
    pool.close().await;
    assert!(matches!(
        operations
            .begin_execution(execution_request("ticket", NOW))
            .await,
        Err(StorageError::Unavailable { .. })
    ));
}

#[tokio::test]
async fn a11_corrupt_task_status_is_not_reported_as_not_found() {
    let (pool, _temp) = pool().await;
    seed_resumable(&pool).await;
    sqlx::query("UPDATE tasks SET status = 'bogus' WHERE id = 'task'")
        .execute(&pool)
        .await
        .expect("corrupt task status");
    let result = stack(&pool, Some(snapshot()), false)
        .resume(resume_request(
            execution_request("ticket", NOW),
            CancellationToken::new(),
        ))
        .await;
    assert!(
        matches!(
            result,
            Err(ApprovalError::Storage(StorageError::Corrupt { .. }))
        ),
        "corruption must stay corruption, got {result:?}"
    );
    assert_eq!(ticket_row(&pool, "ticket").await, None);
}

#[tokio::test]
async fn a07_concurrent_resumes_of_one_task_execute_once_and_keep_the_winners_locks() {
    let _serialized = CONCURRENT_RESUME_TESTS.lock().await;
    let (pool, _temp) = pool().await;
    seed_resumable(&pool).await;
    let resume = Arc::new(stack(&pool, Some(snapshot()), false));
    let left = resume.clone();
    let right = resume.clone();
    let (first, second) = tokio::join!(
        left.resume(resume_request(
            execution_request("ticket-a", NOW),
            CancellationToken::new(),
        )),
        right.resume(resume_request(
            execution_request("ticket-b", NOW),
            CancellationToken::new(),
        )),
    );
    let first = first.expect("first resume completes");
    let second = second.expect("second resume completes");
    let executed = [&first, &second]
        .iter()
        .filter(|outcome| matches!(outcome, ResumeOutcome::Executing))
        .count();
    assert_eq!(
        executed, 1,
        "exactly one resume may execute: {first:?} / {second:?}"
    );
    let refused = if first == ResumeOutcome::Executing {
        &second
    } else {
        &first
    };
    assert!(
        matches!(
            refused,
            ResumeOutcome::TaskHoldsResources { key } if key == "worktree"
        ) || *refused
            == ResumeOutcome::ApprovalNotGranted {
                approval_id: "approval".to_string()
            },
        "the serialized loser must refuse without touching the winner's locks, got {refused:?}"
    );
    assert_eq!(
        task_locks(&pool, "task").await,
        1,
        "the winner keeps its locks"
    );
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM operations").await, 1);
    assert_eq!(
        count(&pool, "SELECT COUNT(*) FROM sandbox_tickets").await,
        1
    );
}

#[tokio::test]
async fn a06_leases_outside_the_requested_set_are_refused_without_touching_them() {
    let (pool, _temp) = pool().await;
    seed_resumable(&pool).await;
    SqliteResourceLockRepository::new(pool.clone())
        .acquire_all(lock_request("task", &["worktree", "other"], 120_000))
        .await
        .expect("task already holds leases");
    let outcome = stack(&pool, Some(snapshot()), false)
        .resume(resume_request(
            execution_request("ticket", NOW),
            CancellationToken::new(),
        ))
        .await
        .expect("held leases are a documented outcome");
    assert_eq!(
        outcome,
        ResumeOutcome::TaskHoldsResources {
            key: "other".to_string(),
        }
    );
    assert_eq!(
        task_locks(&pool, "task").await,
        2,
        "leases are neither added nor released"
    );
    assert_eq!(ticket_row(&pool, "ticket").await, None);
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM operations").await, 0);
}

async fn lease_expiry(pool: &SqlitePool, key: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT expires_at FROM resource_locks WHERE owner_task_id = 'task' AND key = ?",
    )
    .bind(key)
    .fetch_one(pool)
    .await
    .expect("lease expiry")
}

#[tokio::test]
async fn a06_scheduler_acquired_leases_are_confirmed_and_refreshed() {
    let (pool, _temp) = pool().await;
    seed_resumable(&pool).await;
    // Spec §10.3 steps 7-8: the Scheduler already acquired exactly the requested keys, with a
    // short lease, before the Task became Running.
    SqliteResourceLockRepository::new(pool.clone())
        .acquire_all(lock_request("task", &KEYS, NOW + 5))
        .await
        .expect("scheduler acquired the requested keys");
    assert_eq!(lease_expiry(&pool, "worktree").await, (NOW + 5) as i64);
    let outcome = stack(&pool, Some(snapshot()), false)
        .resume(resume_request(
            execution_request("ticket", NOW),
            CancellationToken::new(),
        ))
        .await
        .expect("ownership is confirmed");
    assert_eq!(outcome, ResumeOutcome::Executing);
    assert_eq!(
        task_locks(&pool, "task").await,
        1,
        "still exactly the requested leases"
    );
    assert!(
        lease_expiry(&pool, "worktree").await > (NOW + 5) as i64,
        "the idempotent same-owner acquisition refreshes the TTL"
    );
    assert_eq!(
        ticket_row(&pool, "ticket").await,
        Some((
            (NOW + TICKET_TTL_MILLIS) as i64,
            1,
            Some(NOW as i64),
            "write_file".to_string(),
            0
        ))
    );
}

#[tokio::test]
async fn a06_expired_leases_are_not_held_and_do_not_block_the_resume() {
    let (pool, _temp) = pool().await;
    seed_resumable(&pool).await;
    SqliteResourceLockRepository::new(pool.clone())
        .acquire_all(lock_request("task", &KEYS, 1))
        .await
        .expect("seed an expired lease");
    let outcome = stack(&pool, Some(snapshot()), false)
        .resume(resume_request(
            execution_request("ticket", NOW),
            CancellationToken::new(),
        ))
        .await
        .expect("an expired lease is not ownership");
    assert_eq!(outcome, ResumeOutcome::Executing);
    assert_eq!(
        task_locks(&pool, "task").await,
        1,
        "exactly the requested leases remain"
    );
    assert!(lease_expiry(&pool, "worktree").await > NOW as i64);
    assert_eq!(
        ticket_row(&pool, "ticket").await,
        Some((
            (NOW + TICKET_TTL_MILLIS) as i64,
            1,
            Some(NOW as i64),
            "write_file".to_string(),
            0
        ))
    );
}

#[tokio::test]
async fn a06_zero_resource_resume_rejects_an_ended_attempt() {
    let (pool, _temp) = pool().await;
    seed_resumable(&pool).await;
    sqlx::query("UPDATE attempts SET ended_at = 1 WHERE id = 'attempt'")
        .execute(&pool)
        .await
        .expect("end the bound Attempt");
    let mut request = resume_request(execution_request("ticket", NOW), CancellationToken::new());
    request.resource_keys.clear();

    let result = stack(&pool, Some(snapshot()), false).resume(request).await;

    assert!(
        matches!(
            result,
            Err(ApprovalError::Lock(LockError::AttemptNotActive {
                ref task_id,
                ref attempt_id,
            })) if task_id == "task" && attempt_id == "attempt"
        ),
        "zero-resource resume must reject an ended Attempt, got {result:?}"
    );
    assert_eq!(ticket_row(&pool, "ticket").await, None);
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM operations").await, 0);
}

#[tokio::test]
async fn a04_one_approval_authorizes_exactly_one_execution() {
    let (pool, _temp) = pool().await;
    seed_resumable(&pool).await;
    let operations = SqliteOperationLedger::new(pool.clone());
    operations
        .begin_execution(execution_request("ticket", NOW))
        .await
        .expect("first execution");
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT status FROM approvals WHERE id = 'approval'")
            .fetch_one(&pool)
            .await
            .expect("approval status"),
        "consumed"
    );
    let mut second = execution_request("ticket-2", NOW + 1);
    second.operation.operation_id = OperationId::new("operation-2");
    let rejected = operations.begin_execution(second).await;
    assert!(
        matches!(
            rejected,
            Err(StorageError::Conflict { ref resource }) if resource.contains("already consumed")
        ),
        "a consumed approval must not start a second execution, got {rejected:?}"
    );
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM operations").await, 1);
    assert_eq!(ticket_row(&pool, "ticket-2").await, None);
}

#[tokio::test]
async fn a03_decide_is_retryable_after_a_failed_task_transition() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "task", TaskStatus::Running).await;
    let failing = ApprovalControl::new(
        SqliteApprovalRepository::new(pool.clone()),
        FlakyTasks {
            inner: SqliteTaskLedger::new(pool.clone()),
            fail_commit: true,
        },
        tokens(),
    );
    failing
        .request(ApprovalRequest {
            task_id: TaskId::new("task"),
            attempt_id: AttemptId::new("attempt"),
            approval_id: ApprovalId::new("approval"),
            worktree_head: snapshot().head,
            snapshot_hash: "snapshot-hash".to_string(),
            now_millis: 2,
            revoked_tokens: Vec::new(),
        })
        .await
        .expect("enter waiting");
    let failed = failing
        .decide(
            &TaskId::new("task"),
            &ApprovalId::new("approval"),
            true,
            3,
            CancellationToken::new(),
        )
        .await
        .expect_err("the Task transition fails");
    assert!(matches!(
        failed,
        ApprovalError::Storage(StorageError::Unavailable { .. })
    ));
    assert_eq!(task_status(&pool, "task").await, "waiting_approval");

    let retry = ApprovalControl::new(
        SqliteApprovalRepository::new(pool.clone()),
        SqliteTaskLedger::new(pool.clone()),
        tokens(),
    );
    assert_eq!(
        retry
            .decide(
                &TaskId::new("task"),
                &ApprovalId::new("approval"),
                true,
                4,
                CancellationToken::new()
            )
            .await
            .expect("retrying the same decision succeeds"),
        ApprovalOutcome::Granted
    );
    assert_eq!(task_status(&pool, "task").await, "queued");
    assert!(
        matches!(
            retry
                .decide(
                    &TaskId::new("task"),
                    &ApprovalId::new("approval"),
                    false,
                    5,
                    CancellationToken::new()
                )
                .await,
            Err(ApprovalError::Storage(StorageError::Conflict { .. }))
        ),
        "a different decision is still a conflict"
    );
}

#[tokio::test]
async fn a03_decide_is_idempotent_end_to_end() {
    let (pool, _temp) = pool().await;
    seed_task(&pool, "task", TaskStatus::Running).await;
    let gate = ApprovalControl::new(
        SqliteApprovalRepository::new(pool.clone()),
        SqliteTaskLedger::new(pool.clone()),
        tokens(),
    );
    gate.request(ApprovalRequest {
        task_id: TaskId::new("task"),
        attempt_id: AttemptId::new("attempt"),
        approval_id: ApprovalId::new("approval"),
        worktree_head: snapshot().head,
        snapshot_hash: "snapshot-hash".to_string(),
        now_millis: 2,
        revoked_tokens: Vec::new(),
    })
    .await
    .expect("enter waiting");
    let decision = |granted: bool, now: u64| {
        let gate = &gate;
        async move {
            gate.decide(
                &TaskId::new("task"),
                &ApprovalId::new("approval"),
                granted,
                now,
                CancellationToken::new(),
            )
            .await
        }
    };
    assert_eq!(
        decision(true, 3).await.expect("first decision"),
        ApprovalOutcome::Granted
    );
    assert_eq!(
        decision(true, 4).await.expect("retrying the same decision"),
        ApprovalOutcome::Granted,
        "a fully committed decision must be retryable"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM task_events WHERE kind = 'approval_resolved'"
        )
        .await,
        1,
        "a retry must not write a second event"
    );
    assert_eq!(
        count(&pool, "SELECT COUNT(*) FROM outbox").await,
        2,
        "request + one resolution only"
    );
    assert_eq!(task_status(&pool, "task").await, "queued");
    assert!(matches!(
        decision(false, 5).await,
        Err(ApprovalError::Storage(StorageError::Conflict { .. }))
    ));
    assert_eq!(task_status(&pool, "task").await, "queued");
}

/// Operation ledger double that can park inside `begin_execution` until released.
#[derive(Clone)]
struct ParkingOperations {
    inner: SqliteOperationLedger,
    park: bool,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl OperationRepository for ParkingOperations {
    async fn create(
        &self,
        operation: OperationRecord,
        idempotency_key: String,
    ) -> Result<(), StorageError> {
        self.inner.create(operation, idempotency_key).await
    }

    async fn claim(&self, operation_id: &OperationId) -> Result<(), StorageError> {
        self.inner.claim(operation_id).await
    }

    async fn complete(
        &self,
        operation_id: &OperationId,
        result_json: String,
        completed_at_millis: u64,
    ) -> Result<(), StorageError> {
        self.inner
            .complete(operation_id, result_json, completed_at_millis)
            .await
    }

    async fn find_by_idempotency_key(
        &self,
        idempotency_key: &str,
    ) -> Result<Option<OperationRecord>, StorageError> {
        self.inner.find_by_idempotency_key(idempotency_key).await
    }

    async fn begin_execution(
        &self,
        request: OperationExecutionRequest,
    ) -> Result<(), StorageError> {
        if self.park {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.inner.begin_execution(request).await
    }

    async fn complete_execution(
        &self,
        completion: OperationCompletion,
    ) -> Result<(), StorageError> {
        self.inner.complete_execution(completion).await
    }
}

type ParkingStack = ApprovalResume<
    SqliteApprovalRepository,
    FlakyTasks,
    SqliteResourceLockRepository,
    SnapshotValidator<FixedWorktree>,
    ParkingOperations,
>;

fn parking_stack(pool: &SqlitePool, operations: ParkingOperations) -> ParkingStack {
    ApprovalResume::new(
        SqliteApprovalRepository::new(pool.clone()),
        FlakyTasks {
            inner: SqliteTaskLedger::new(pool.clone()),
            fail_commit: false,
        },
        ResourceArbiter::new(
            SqliteResourceLockRepository::new(pool.clone()),
            ResourceLockPolicy::default(),
        ),
        SnapshotValidator::new(FixedWorktree {
            snapshot: Some(snapshot()),
        }),
        operations,
        tokens(),
    )
}

fn parking_operations(
    pool: &SqlitePool,
    park: bool,
) -> (ParkingOperations, Arc<Notify>, Arc<Notify>) {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    (
        ParkingOperations {
            inner: SqliteOperationLedger::new(pool.clone()),
            park,
            entered: entered.clone(),
            release: release.clone(),
        },
        entered,
        release,
    )
}

#[tokio::test]
async fn a07_two_resume_instances_over_one_ledger_execute_once_and_keep_the_winners_locks() {
    let _serialized = CONCURRENT_RESUME_TESTS.lock().await;
    let (pool, _temp) = pool().await;
    seed_resumable(&pool).await;
    // Instance A parks inside acquire_all: it has passed the held-lease check but owns nothing
    // yet. Instance B is a different ApprovalResume over the same ledger. With a per-instance
    // guard B runs all the way to Executing, and A's later failure releases B's leases; the
    // process-wide guard keeps B waiting instead.
    let (locks, entered, release) = parking_locks(&pool, true);
    let a_stack = stack_with_locks(&pool, locks.clone());
    let a = tokio::spawn(async move {
        a_stack
            .resume(resume_request(
                execution_request("ticket-a", NOW),
                CancellationToken::new(),
            ))
            .await
    });
    entered.notified().await;
    let b_stack = stack_with_locks(&pool, locks);
    let b = spawn_resume_parked_on_guard(async move {
        b_stack
            .resume(resume_request(
                execution_request("ticket-b", NOW),
                CancellationToken::new(),
            ))
            .await
    })
    .await;
    assert_eq!(
        count(&pool, "SELECT COUNT(*) FROM operations").await,
        0,
        "B must not execute while A is inside the resume sequence"
    );
    release.notify_one();
    let a = a.await.expect("join A");
    let b = b.await.expect("join B");
    let executed = [&a, &b]
        .iter()
        .filter(|outcome| matches!(outcome, Ok(ResumeOutcome::Executing)))
        .count();
    assert_eq!(executed, 1, "exactly one resume may execute: {a:?} / {b:?}");
    assert_eq!(
        task_locks(&pool, "task").await,
        1,
        "the loser must not release the winner's leases: {a:?} / {b:?}"
    );
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM operations").await, 1);
    assert_eq!(
        count(&pool, "SELECT COUNT(*) FROM sandbox_tickets").await,
        1
    );
}

/// Resource-lock repository whose first acquisition parks before touching the ledger.
#[derive(Clone)]
struct ParkingLocks {
    pool: SqlitePool,
    park_first: Arc<std::sync::atomic::AtomicBool>,
    fail_release: Arc<std::sync::atomic::AtomicBool>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl ResourceLockRepository for ParkingLocks {
    async fn acquire_all(
        &self,
        request: ResourceLeaseRequest,
    ) -> Result<Vec<ResourceLease>, LockError> {
        if self
            .park_first
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.entered.notify_one();
            self.release.notified().await;
        }
        SqliteResourceLockRepository::new(self.pool.clone())
            .acquire_all(request)
            .await
    }

    async fn renew_all(
        &self,
        request: ResourceLeaseRequest,
    ) -> Result<Vec<ResourceLease>, LockError> {
        SqliteResourceLockRepository::new(self.pool.clone())
            .renew_all(request)
            .await
    }

    async fn release_all(
        &self,
        task_id: &TaskId,
        attempt_id: &AttemptId,
    ) -> Result<usize, LockError> {
        if self.fail_release.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(LockError::NotOwner {
                task_id: task_id.to_string(),
                key: "injected release failure".to_string(),
            });
        }
        SqliteResourceLockRepository::new(self.pool.clone())
            .release_all(task_id, attempt_id)
            .await
    }

    async fn release_all_if_status(
        &self,
        task_id: &TaskId,
        attempt_id: &AttemptId,
        statuses: &[TaskStatus],
    ) -> Result<usize, LockError> {
        // Same injection as `release_all`; the fence itself is the real repository's.
        if self.fail_release.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(LockError::NotOwner {
                task_id: task_id.to_string(),
                key: "injected release failure".to_string(),
            });
        }
        SqliteResourceLockRepository::new(self.pool.clone())
            .release_all_if_status(task_id, attempt_id, statuses)
            .await
    }
    async fn active_leases(&self) -> Result<Vec<ResourceLeaseStatus>, StorageError> {
        SqliteResourceLockRepository::new(self.pool.clone())
            .active_leases()
            .await
    }
}

type ParkingLockStack = ApprovalResume<
    SqliteApprovalRepository,
    FlakyTasks,
    ParkingLocks,
    SnapshotValidator<FixedWorktree>,
    SqliteOperationLedger,
>;

fn parking_locks(pool: &SqlitePool, park_first: bool) -> (ParkingLocks, Arc<Notify>, Arc<Notify>) {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    (
        ParkingLocks {
            pool: pool.clone(),
            park_first: Arc::new(std::sync::atomic::AtomicBool::new(park_first)),
            fail_release: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            entered: entered.clone(),
            release: release.clone(),
        },
        entered,
        release,
    )
}

fn stack_with_locks(pool: &SqlitePool, locks: ParkingLocks) -> ParkingLockStack {
    ApprovalResume::new(
        SqliteApprovalRepository::new(pool.clone()),
        FlakyTasks {
            inner: SqliteTaskLedger::new(pool.clone()),
            fail_commit: false,
        },
        ResourceArbiter::new(locks, ResourceLockPolicy::default()),
        SnapshotValidator::new(FixedWorktree {
            snapshot: Some(snapshot()),
        }),
        SqliteOperationLedger::new(pool.clone()),
        tokens(),
    )
}

#[tokio::test]
async fn a06_cancelling_while_waiting_for_the_task_guard_returns_promptly() {
    let _serialized = CONCURRENT_RESUME_TESTS.lock().await;
    let (pool, _temp) = pool().await;
    seed_resumable(&pool).await;
    let (parking, entered, release) = parking_operations(&pool, true);
    // One shared instance: the second resume must wait on the same Task guard as the first.
    let shared = Arc::new(parking_stack(&pool, parking));
    let first = {
        let stack = shared.clone();
        tokio::spawn(async move {
            stack
                .resume(resume_request(
                    execution_request("ticket-a", NOW),
                    CancellationToken::new(),
                ))
                .await
                .expect("first resume completes")
        })
    };
    entered.notified().await;

    let cancellation = CancellationToken::new();
    let waiting = {
        let stack = shared.clone();
        let cancellation = cancellation.clone();
        spawn_resume_parked_on_guard(async move {
            stack
                .resume(resume_request(
                    execution_request("ticket-b", NOW),
                    cancellation,
                ))
                .await
                .expect("waiting resume completes")
        })
        .await
    };
    cancellation.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("cancelling the guard wait must not block")
        .expect("join waiting resume");
    assert_eq!(outcome, ResumeOutcome::Cancelled);
    assert_eq!(
        task_locks(&pool, "task").await,
        1,
        "the parked resume keeps its leases"
    );

    release.notify_one();
    assert_eq!(first.await.expect("join first"), ResumeOutcome::Executing);
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM operations").await, 1);
    assert_eq!(
        count(&pool, "SELECT COUNT(*) FROM sandbox_tickets").await,
        1
    );
}

#[tokio::test]
async fn a06_cancelled_lock_wait_leaves_leases_the_task_already_held_untouched() {
    let (pool, _temp) = pool().await;
    seed_resumable(&pool).await;
    seed_task(&pool, "other", TaskStatus::Running).await;
    let locks = SqliteResourceLockRepository::new(pool.clone());
    locks
        .acquire_all(lock_request("task", &["mine"], 120_000))
        .await
        .expect("task holds a lease");
    locks
        .acquire_all(lock_request("other", &["wanted"], 120_000))
        .await
        .expect("other task holds the wanted key");
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let result = ResourceArbiter::new(locks, ResourceLockPolicy::default())
        .acquire_with_wait(
            TaskId::new("task"),
            AttemptId::new("attempt"),
            vec!["wanted".to_string()],
            NOW,
            60_000,
            cancellation,
        )
        .await;
    assert!(matches!(result, Err(LockError::Cancelled { .. })));
    assert_eq!(
        task_locks(&pool, "task").await,
        1,
        "a cancelled wait must not release leases the Task already held"
    );
}

const DECIDE_TASK: &str = "decide-task";
const DECIDE_TASK_ATTEMPT: &str = "attempt-decide-task";

// Both callers must run at the same time to race the approval read and the Task transition.
// Uses its own Task id: the per-Task guard registry is process-wide and shared by every test.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a03_concurrent_decide_retries_of_one_decision_agree() {
    let (first_pool, _first_temp) = pool().await;
    seed_task(&first_pool, DECIDE_TASK, TaskStatus::Running).await;
    let gate = Arc::new(racing_gate(&first_pool));
    gate.request(ApprovalRequest {
        task_id: TaskId::new(DECIDE_TASK),
        attempt_id: AttemptId::new(DECIDE_TASK_ATTEMPT),
        approval_id: ApprovalId::new("approval"),
        worktree_head: snapshot().head,
        snapshot_hash: "snapshot-hash".to_string(),
        now_millis: 2,
        revoked_tokens: Vec::new(),
    })
    .await
    .expect("enter waiting");
    let (left, right) = tokio::join!(
        spawn_decide(gate.clone(), true),
        spawn_decide(gate.clone(), true)
    );
    assert_eq!(left.expect("first grant"), ApprovalOutcome::Granted);
    assert_eq!(
        right.expect("concurrent retry"),
        ApprovalOutcome::Granted,
        "a concurrent retry of the same decision must see the committed outcome"
    );
    assert_eq!(
        count(
            &first_pool,
            "SELECT COUNT(*) FROM task_events WHERE kind = 'approval_resolved'"
        )
        .await,
        1
    );
    assert_eq!(task_status(&first_pool, DECIDE_TASK).await, "queued");

    // A concurrent different decision is still a conflict for exactly one caller.
    let (second_pool, _second_temp) = pool().await;
    seed_task(&second_pool, DECIDE_TASK, TaskStatus::Running).await;
    let gate = Arc::new(racing_gate(&second_pool));
    gate.request(ApprovalRequest {
        task_id: TaskId::new(DECIDE_TASK),
        attempt_id: AttemptId::new(DECIDE_TASK_ATTEMPT),
        approval_id: ApprovalId::new("approval"),
        worktree_head: snapshot().head,
        snapshot_hash: "snapshot-hash".to_string(),
        now_millis: 2,
        revoked_tokens: Vec::new(),
    })
    .await
    .expect("enter waiting");
    let (granted, denied) = tokio::join!(
        spawn_decide(gate.clone(), true),
        spawn_decide(gate.clone(), false)
    );
    match (granted, denied) {
        (Ok(_), Err(ApprovalError::Storage(StorageError::Conflict { .. })))
        | (Err(ApprovalError::Storage(StorageError::Conflict { .. })), Ok(_)) => {}
        other => panic!("exactly one decision wins, the other conflicts: {other:?}"),
    }
}

#[tokio::test]
async fn a05_failed_release_after_the_drift_commit_still_reports_needs_human_check() {
    let (pool, _temp) = pool().await;
    seed_resumable(&pool).await;
    let (locks, _, _) = parking_locks(&pool, false);
    locks
        .fail_release
        .store(true, std::sync::atomic::Ordering::SeqCst);
    // The Worktree cannot be confirmed, so `resume` commits `NeedsHumanCheck`; the release
    // that follows must not hide the committed outcome.
    let stack: ParkingLockStack = ApprovalResume::new(
        SqliteApprovalRepository::new(pool.clone()),
        FlakyTasks {
            inner: SqliteTaskLedger::new(pool.clone()),
            fail_commit: false,
        },
        ResourceArbiter::new(locks, ResourceLockPolicy::default()),
        SnapshotValidator::new(FixedWorktree { snapshot: None }),
        SqliteOperationLedger::new(pool.clone()),
        tokens(),
    );
    let outcome = stack
        .resume(resume_request(
            execution_request("ticket", NOW),
            CancellationToken::new(),
        ))
        .await
        .expect("the committed transition must not be hidden by a release failure");
    assert!(
        matches!(outcome, ResumeOutcome::NeedsHumanCheck { .. }),
        "got {outcome:?}"
    );
    assert_eq!(task_status(&pool, "task").await, "needs_human_check");
    assert_eq!(ticket_row(&pool, "ticket").await, None);
}

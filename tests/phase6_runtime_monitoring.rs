// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 6 runtime status monitoring acceptance tests.

use std::sync::Arc;

use async_trait::async_trait;
use octog::adapters::storage::sqlite::ledger::SqliteTaskLedger;
use octog::adapters::storage::sqlite::open;
use octog::adapters::storage::sqlite::{
    migration_delta_after_second_run, resource_locks::SqliteResourceLockRepository,
};
use octog::contracts::errors::LockError;
use octog::contracts::errors::StorageError;
use octog::contracts::models::{AttemptId, TaskId, TaskStatus};
use octog::contracts::monitoring::{
    ResourceLeaseStatus, RuntimeQueueSummary, RuntimeRecentError, RuntimeSnapshotError,
};
use octog::contracts::ports::{
    CreateTaskRequest, ResourceLease, ResourceLeaseRequest, ResourceLockRepository,
    RuntimeMonitoring, TaskRepository, TaskTransition,
};
use octog::runtime::status_monitor::{RuntimeQueue, RuntimeQueueState, RuntimeStatusMonitor};
use serde_json::json;
use tempfile::TempDir;

#[derive(Debug, Default)]
struct MemoryLocks {
    leases: Vec<ResourceLeaseStatus>,
}

#[async_trait]
impl ResourceLockRepository for MemoryLocks {
    async fn acquire_all(
        &self,
        _request: ResourceLeaseRequest,
    ) -> Result<Vec<ResourceLease>, LockError> {
        Ok(Vec::new())
    }

    async fn renew_all(
        &self,
        _request: ResourceLeaseRequest,
    ) -> Result<Vec<ResourceLease>, LockError> {
        Ok(Vec::new())
    }

    async fn release_all(
        &self,
        _task_id: &TaskId,
        _attempt_id: &AttemptId,
    ) -> Result<usize, LockError> {
        Ok(0)
    }

    async fn release_all_if_status(
        &self,
        task_id: &TaskId,
        attempt_id: &AttemptId,
        _statuses: &[TaskStatus],
    ) -> Result<usize, LockError> {
        // This double keeps no Task state, so there is nothing to fence: the
        // unconditional release is the whole behaviour it models.
        self.release_all(task_id, attempt_id).await
    }
    async fn active_leases(
        &self,
    ) -> Result<Vec<ResourceLeaseStatus>, octog::contracts::errors::StorageError> {
        Ok(self.leases.clone())
    }
}

#[derive(Debug)]
struct EmptyQueue;

impl RuntimeQueueState for EmptyQueue {
    fn pending_submissions(&self) -> u64 {
        0
    }
    fn queued(&self) -> u64 {
        0
    }
    fn running(&self) -> u64 {
        0
    }
    fn capacity(&self) -> [u64; 3] {
        [6, 3, 1]
    }
}

fn monitor(
    tasks: Arc<SqliteTaskLedger>,
    locks: MemoryLocks,
    error: Box<dyn Fn() -> Option<RuntimeRecentError> + Send + Sync>,
) -> RuntimeStatusMonitor<SqliteTaskLedger, MemoryLocks> {
    RuntimeStatusMonitor::new(
        Arc::try_unwrap(tasks)
            .unwrap_or_else(|_task| unreachable!("test owns one ledger reference")),
        locks,
        RuntimeQueue::new(Arc::new(EmptyQueue)),
        vec!["acp:codex".to_string()],
        vec!["acp:claude-code".to_string(), "acp:codex".to_string()],
        Vec::new(),
    )
    .with_injected_error(error)
}

async fn repository() -> (
    SqliteTaskLedger,
    SqliteResourceLockRepository,
    sqlx::SqlitePool,
    TempDir,
) {
    let temp = TempDir::new().expect("temporary directory");
    let pool = open(&temp.path().join("octog.db"))
        .await
        .expect("open SQLite");
    migration_delta_after_second_run(&pool)
        .await
        .expect("run migrations");
    (
        SqliteTaskLedger::new(pool.clone()),
        SqliteResourceLockRepository::new(pool.clone()),
        pool,
        temp,
    )
}

async fn seed_attempt(pool: &sqlx::SqlitePool, task: &str, attempt: &str) {
    sqlx::query("INSERT OR IGNORE INTO sessions (id, created_at) VALUES ('session', 1)")
        .execute(pool)
        .await
        .expect("seed session");
    sqlx::query(
        "INSERT INTO attempts (id, task_id, session_id, reason, started_at) \
         VALUES (?, ?, 'session', 'initial', 1)",
    )
    .bind(attempt)
    .bind(task)
    .execute(pool)
    .await
    .expect("seed attempt");
}

fn sensitive_error() -> RuntimeRecentError {
    RuntimeRecentError {
        source: "task".to_string(),
        kind: "failed".to_string(),
        message: "engine unavailable: startup failed".to_string(),
        observed_at_millis: 2,
    }
}

#[tokio::test]
async fn a01_normal_snapshot_is_stable_and_complete() {
    let (tasks, _locks, _pool, _temp) = repository().await;
    let _task = tasks
        .create(CreateTaskRequest {
            task_id: TaskId::new("current"),
            status: TaskStatus::Running,
            created_at_millis: 1,
        })
        .await
        .expect("create current task");
    let monitor = RuntimeStatusMonitor::new(
        tasks,
        MemoryLocks::default(),
        RuntimeQueue::new(Arc::new(EmptyQueue)),
        vec!["acp:codex".to_string()],
        vec!["acp:claude-code".to_string(), "acp:codex".to_string()],
        Vec::new(),
    );

    let snapshot = monitor.snapshot().await.expect("runtime snapshot");
    assert_eq!(snapshot.tasks.counts.len(), TaskStatus::ALL.len());
    assert_eq!(snapshot.tasks.current_task_id.as_deref(), Some("current"));
    assert_eq!(snapshot.queue.pending_submissions, 0);
    assert_eq!(snapshot.queue.queued, 0);
    assert_eq!(snapshot.queue.running, 0);
    assert_eq!(snapshot.queue.capacity, [6, 3, 1]);
    assert_eq!(snapshot.engines.registered, ["acp:codex".to_string()]);
    assert_eq!(
        snapshot.engines.preferred,
        ["acp:claude-code".to_string(), "acp:codex".to_string()]
    );
    assert!(snapshot.engines.fallback.is_empty());
    assert!(snapshot.resources.is_empty());
    assert!(snapshot.recent_error.is_none());
    let serialized = json!({
        "tasks": snapshot.tasks,
        "queue": snapshot.queue,
        "engines": snapshot.engines,
        "resources": snapshot.resources,
        "recent_error": snapshot.recent_error,
    })
    .to_string();
    assert!(serialized.contains(r#""status":"running""#));
}

#[tokio::test]
async fn a02_error_snapshot_contains_sanitized_recent_error() {
    let (tasks, _locks, _pool, _temp) = repository().await;
    let mut failed = tasks
        .create(CreateTaskRequest {
            task_id: TaskId::new("failed-task"),
            status: TaskStatus::Running,
            created_at_millis: 1,
        })
        .await
        .expect("create failed task");
    tasks
        .commit_transition(TaskTransition {
            task_id: TaskId::new("failed-task"),
            from: TaskStatus::Running,
            to: TaskStatus::Failed,
            event_kind: "task.failed".to_string(),
            event_payload: json!({"task_id": "failed-task"}).to_string(),
            outbox_event_id: "task-failed-failed-task".to_string(),
            outbox_topic: "task.lifecycle".to_string(),
            timestamp_millis: 2,
        })
        .await
        .expect("fail task");
    failed.status = TaskStatus::Failed;
    failed.updated_at_millis = 2;

    let expected = sensitive_error();
    let expected_copy = expected.clone();
    let monitor = monitor(
        Arc::new(tasks),
        MemoryLocks::default(),
        Box::new(move || Some(expected_copy.clone())),
    );
    let snapshot = monitor.snapshot().await.expect("runtime snapshot");
    assert_eq!(
        snapshot.tasks.recent_failed_task_id.as_deref(),
        Some("failed-task")
    );
    assert_eq!(snapshot.tasks.recent_failed_at_millis, Some(2));
    assert_eq!(snapshot.recent_error, Some(expected));
}

#[tokio::test]
async fn a03_snapshot_excludes_sensitive_fields() {
    let (tasks, locks, pool, _temp) = repository().await;
    tasks
        .create(CreateTaskRequest {
            task_id: TaskId::new("task-with-path"),
            status: TaskStatus::Failed,
            created_at_millis: 1,
        })
        .await
        .expect("create task");
    seed_attempt(&pool, "task-with-path", "attempt").await;
    locks
        .acquire_all(ResourceLeaseRequest {
            task_id: TaskId::new("task-with-path"),
            attempt_id: AttemptId::new("attempt"),
            keys: vec!["D:/private/worktree".to_string()],
            now_millis: 0,
            expires_at_millis: 10,
        })
        .await
        .expect("acquire durable lock");

    let monitor = monitor(
        Arc::new(tasks),
        MemoryLocks {
            leases: vec![ResourceLeaseStatus {
                key: "D:/private/worktree".to_string(),
                owner_task_id: "task-with-path".to_string(),
                owner_attempt_id: "attempt".to_string(),
                expires_at_millis: 10,
            }],
        },
        Box::new(|| Some(sensitive_error())),
    );
    let snapshot = monitor.snapshot().await.expect("runtime snapshot");
    let serialized = serde_json::to_string(&snapshot).expect("serialize snapshot");
    assert!(
        snapshot
            .resources
            .iter()
            .any(|lease| lease.key == "resource:path")
    );
    assert!(!serialized.contains("D:/private/worktree"));
    assert!(!serialized.contains(r#""key":"D:\private\worktree""#));
    assert!(!serialized.contains("api_key"));
    assert!(!serialized.contains("authorization"));
    assert!(!serialized.contains("prompt"));
    assert!(!serialized.contains("model_output"));
    assert!(!serialized.contains("result_json"));
    assert!(!serialized.contains("args_hash"));
    assert!(!serialized.contains("C:/Users"));
    assert!(snapshot.tasks.counts.iter().all(|count| count.count <= 1));
}

#[tokio::test]
async fn a05_snapshot_excludes_expired_leases() {
    let (tasks, _locks, _pool, _temp) = repository().await;
    tasks
        .create(CreateTaskRequest {
            task_id: TaskId::new("expired-task"),
            status: TaskStatus::Created,
            created_at_millis: 1,
        })
        .await
        .expect("create expired task");

    let monitor = monitor(
        Arc::new(tasks),
        MemoryLocks {
            leases: vec![
                ResourceLeaseStatus {
                    key: "expired".to_string(),
                    owner_task_id: "expired-task".to_string(),
                    owner_attempt_id: "attempt".to_string(),
                    expires_at_millis: 9,
                },
                ResourceLeaseStatus {
                    key: "active".to_string(),
                    owner_task_id: "expired-task".to_string(),
                    owner_attempt_id: "attempt".to_string(),
                    expires_at_millis: 11,
                },
            ],
        },
        Box::new(|| None),
    )
    .with_now_millis(10);
    let snapshot = monitor.snapshot().await.expect("runtime snapshot");
    assert_eq!(snapshot.queue.held_resources, 1);
    // Keys are caller-defined and never echoed; only the opaque class is reported.
    assert_eq!(
        snapshot
            .resources
            .iter()
            .map(|lease| lease.key.as_str())
            .collect::<Vec<_>>(),
        ["resource:other"]
    );
}

#[tokio::test]
async fn a06_snapshot_selects_only_running_task() {
    let (tasks, _locks, _pool, _temp) = repository().await;
    for (task_id, status) in [
        ("created", TaskStatus::Created),
        ("running", TaskStatus::Running),
    ] {
        tasks
            .create(CreateTaskRequest {
                task_id: TaskId::new(task_id),
                status,
                created_at_millis: 1,
            })
            .await
            .expect("create task");
    }

    let monitor = monitor(Arc::new(tasks), MemoryLocks::default(), Box::new(|| None));
    let snapshot = monitor.snapshot().await.expect("runtime snapshot");
    assert_eq!(snapshot.tasks.current_task_id.as_deref(), Some("running"));
}

#[test]
fn a07_storage_corruption_is_not_unavailable() {
    assert_eq!(
        RuntimeSnapshotError::from_storage(StorageError::Corrupt {
            reason: "unexpected row shape".to_string(),
        }),
        RuntimeSnapshotError::Corrupt {
            reason: "monitoring record corrupt".to_string(),
        }
    );
    assert_eq!(
        RuntimeSnapshotError::from_storage(StorageError::Unavailable {
            reason: "database locked".to_string(),
        }),
        RuntimeSnapshotError::Unavailable {
            reason: "monitoring source unavailable".to_string(),
        }
    );
}

#[tokio::test]
async fn a04_empty_state_is_a_valid_snapshot() {
    let (tasks, locks, _pool, _temp) = repository().await;
    let monitor = RuntimeStatusMonitor::new(
        tasks,
        locks,
        RuntimeQueue::new(Arc::new(EmptyQueue)),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );
    let snapshot = monitor.snapshot().await.expect("empty snapshot");
    assert_eq!(snapshot.tasks.current_task_id, None);
    assert_eq!(snapshot.tasks.recent_failed_task_id, None);
    assert_eq!(snapshot.tasks.recent_failed_at_millis, None);
    assert!(snapshot.tasks.counts.iter().all(|count| count.count == 0));
    assert_eq!(
        snapshot.queue,
        RuntimeQueueSummary {
            pending_submissions: 0,
            queued: 0,
            running: 0,
            held_resources: 0,
            capacity: [6, 3, 1],
        }
    );
    assert!(snapshot.engines.registered.is_empty());
    assert!(snapshot.engines.preferred.is_empty());
    assert!(snapshot.engines.fallback.is_empty());
    assert!(snapshot.resources.is_empty());
    assert!(snapshot.recent_error.is_none());
    assert!(
        !serde_json::to_string(&snapshot)
            .expect("serialize empty snapshot")
            .is_empty()
    );
}

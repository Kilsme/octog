// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 6 Watchdog and SSE acceptance tests.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use octog::adapters::http::TaskWatchdogEvent as PublicEvent;
use octog::adapters::http::watchdog_api::{TaskWatchdogEvent, TaskWatchdogEventTx};
use octog::contracts::errors::StorageError;
use octog::contracts::models::{TaskId, TaskStatus};
use octog::contracts::ports::{
    CommittedTaskTransition, CreateTaskRequest, TaskRecord, TaskRepository, TaskTransition,
};
use octog::runtime::watchdog::TaskWatchdog;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct MemoryTasks {
    tasks: Arc<Mutex<Vec<TaskRecord>>>,
    transitions: Arc<Mutex<Vec<TaskTransition>>>,
    fail_list: bool,
}

impl MemoryTasks {
    fn new() -> Self {
        Self {
            tasks: Arc::new(Mutex::new(Vec::new())),
            transitions: Arc::new(Mutex::new(Vec::new())),
            fail_list: false,
        }
    }

    fn record(&self, task_id: &str, status: TaskStatus, updated_at_millis: u64) {
        self.tasks.lock().expect("tasks").push(TaskRecord {
            task_id: TaskId::new(task_id),
            status,
            created_at_millis: 1,
            updated_at_millis,
        });
    }
}

#[async_trait]
impl TaskRepository for MemoryTasks {
    async fn commit_transition(
        &self,
        transition: TaskTransition,
    ) -> Result<CommittedTaskTransition, StorageError> {
        let mut tasks = self.tasks.lock().expect("tasks");
        let task = tasks
            .iter_mut()
            .find(|task| task.task_id == transition.task_id)
            .ok_or_else(|| StorageError::NotFound {
                entity: "task".to_string(),
                id: transition.task_id.as_str().to_string(),
            })?;
        task.status = transition.to;
        task.updated_at_millis = transition.timestamp_millis;
        self.transitions
            .lock()
            .expect("transitions")
            .push(transition);
        Ok(CommittedTaskTransition { event_seq: 1 })
    }

    async fn create(&self, task: CreateTaskRequest) -> Result<TaskRecord, StorageError> {
        let record = TaskRecord {
            task_id: task.task_id,
            status: task.status,
            created_at_millis: task.created_at_millis,
            updated_at_millis: task.created_at_millis,
        };
        self.tasks.lock().expect("tasks").push(record.clone());
        Ok(record)
    }

    async fn get(&self, task_id: &TaskId) -> Result<TaskRecord, StorageError> {
        self.tasks
            .lock()
            .expect("tasks")
            .iter()
            .find(|task| &task.task_id == task_id)
            .cloned()
            .ok_or_else(|| StorageError::NotFound {
                entity: "task".to_string(),
                id: task_id.as_str().to_string(),
            })
    }

    async fn list(&self) -> Result<Vec<TaskRecord>, StorageError> {
        if self.fail_list {
            return Err(StorageError::Unavailable {
                reason: "test failure".to_string(),
            });
        }
        Ok(self.tasks.lock().expect("tasks").clone())
    }
}

#[tokio::test]
async fn a01_watchdog_runs_periodically_and_stops_cleanly() {
    let repository = Arc::new(MemoryTasks::new());
    let watchdog = TaskWatchdog::new(
        repository,
        Duration::from_millis(5),
        Duration::from_secs(30),
    );
    let cancellation = CancellationToken::new();
    let task_cancellation = cancellation.clone();
    let task = tokio::spawn(async move {
        watchdog.run(task_cancellation).await;
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    cancellation.cancel();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("watchdog stops")
        .expect("watchdog task");
}

#[tokio::test]
async fn a02_task_timeout_uses_the_fsm() {
    let repository = MemoryTasks::new();
    repository.record("stale", TaskStatus::Running, 0);
    repository.record("fresh", TaskStatus::Running, u64::MAX);
    let watchdog = TaskWatchdog::new(
        Arc::new(repository.clone()),
        Duration::from_secs(1),
        Duration::from_secs(10),
    );
    let timed_out = watchdog.scan().await.expect("scan tasks");
    assert_eq!(timed_out.len(), 1);
    assert_eq!(timed_out[0].task_id.as_str(), "stale");
    assert_eq!(timed_out[0].status, TaskStatus::Running);
    let tasks = repository.tasks.lock().expect("tasks");
    assert_eq!(tasks[0].status, TaskStatus::Failed);
    assert_eq!(tasks[1].status, TaskStatus::Running);
}

#[tokio::test]
async fn a03_watchdog_error_does_not_kill_the_process() {
    let mut repository = MemoryTasks::new();
    repository.fail_list = true;
    let watchdog = TaskWatchdog::new(
        Arc::new(repository),
        Duration::from_millis(5),
        Duration::from_secs(30),
    );
    let cancellation = CancellationToken::new();
    let task_cancellation = cancellation.clone();
    let run = tokio::spawn(async move {
        watchdog.run(task_cancellation).await;
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    cancellation.cancel();
    tokio::time::timeout(Duration::from_secs(1), run)
        .await
        .expect("watchdog remains alive")
        .expect("watchdog task");
}

#[tokio::test]
async fn a04_sse_stream_preserves_order_and_event_types() {
    let (sender, stream) = TaskWatchdogEventTx::channel();
    tokio::spawn(async move {
        sender.send(TaskWatchdogEvent::timeout("first")).await;
        sender.send(TaskWatchdogEvent::timeout("second")).await;
    });
    let mut events = Vec::new();
    let mut stream = stream.into_inner_for_test();
    while let Some(event) = stream.recv().await {
        events.push(event);
    }
    assert_eq!(
        events,
        vec![
            TaskWatchdogEvent::timeout("first"),
            TaskWatchdogEvent::timeout("second"),
        ]
    );
    assert_eq!(events[0].event_type(), "task_timeout");
}

#[tokio::test]
async fn a05_sse_disconnect_releases_the_stream() {
    let (sender, stream) = TaskWatchdogEventTx::channel();
    drop(stream);
    assert!(!sender.send(TaskWatchdogEvent::timeout("task")).await);
}

#[test]
fn a06_regression_types_are_public() {
    let event = PublicEvent::timeout("task");
    assert_eq!(event.task_id(), "task");
    assert_eq!(event.event_type(), "task_timeout");
}

#[tokio::test]
async fn shutdown_after_a_timeout_stops_before_the_next_transition() {
    struct CancelAfterCommit {
        repository: MemoryTasks,
        shutdown: CancellationToken,
    }
    impl octog::runtime::watchdog::TaskTimeoutSink for CancelAfterCommit {
        fn timed_out(&self, task_id: &str) {
            let commits = self.repository.transitions.lock().unwrap();
            assert_eq!(commits.len(), 1);
            assert_eq!(commits[0].task_id.as_str(), task_id);
            self.shutdown.cancel();
        }
    }

    let repository = MemoryTasks::new();
    repository.record("first", TaskStatus::Running, 0);
    repository.record("second", TaskStatus::Running, 0);
    let shutdown = CancellationToken::new();
    let watchdog = TaskWatchdog::new(
        Arc::new(repository.clone()),
        Duration::from_millis(1),
        Duration::from_secs(1),
    )
    .with_timeout_sink(Arc::new(CancelAfterCommit {
        repository: repository.clone(),
        shutdown: shutdown.clone(),
    }));
    tokio::time::timeout(Duration::from_secs(3), watchdog.run(shutdown))
        .await
        .expect("watchdog should observe shutdown between commits");
    assert_eq!(repository.transitions.lock().unwrap().len(), 1);
    assert_eq!(
        repository.get(&TaskId::new("second")).await.unwrap().status,
        TaskStatus::Running
    );
}

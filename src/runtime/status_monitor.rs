// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Aggregated, sanitized runtime status monitoring (spec section 17.6).

use std::sync::Arc;

use crate::contracts::errors::StorageError;
use crate::contracts::models::TaskStatus;
use crate::contracts::monitoring::{
    EngineStatusSummary, ResourceLeaseStatus, RuntimeQueueSummary, RuntimeRecentError,
    RuntimeSnapshot, RuntimeSnapshotError, TaskStatusSummary,
};
use crate::contracts::ports::{ResourceLockRepository, TaskRepository};
use async_trait::async_trait;
use futures_util::future::BoxFuture;

type SummaryReader<T> =
    for<'a> fn(&'a T, &'a [TaskStatus]) -> BoxFuture<'a, Result<TaskStatusSummary, StorageError>>;

/// Aggregates existing persistence and scheduler state into one sanitized snapshot.
pub struct RuntimeStatusMonitor<
    T,
    L,
    F = fn(TaskStatus) -> bool,
    E = Box<dyn Fn() -> Option<RuntimeRecentError> + Send + Sync>,
> {
    tasks: T,
    summary_reader: Option<SummaryReader<T>>,
    locks: L,
    queue: RuntimeQueue,
    engine_ids: Vec<String>,
    preferred_engines: Vec<String>,
    fallback_engines: Vec<String>,
    now_millis: u64,
    clock: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    recent_error_source: F,
    injected_error: E,
}

impl<T, L, F, E> std::fmt::Debug for RuntimeStatusMonitor<T, L, F, E>
where
    T: std::fmt::Debug,
    L: std::fmt::Debug,
{
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RuntimeStatusMonitor")
            .field("tasks", &self.tasks)
            .field("locks", &self.locks)
            .field("queue", &self.queue)
            .field("engine_ids", &self.engine_ids)
            .finish_non_exhaustive()
    }
}

impl<T, L> RuntimeStatusMonitor<T, L> {
    /// Creates a monitor with no recent operational error.
    pub fn new(
        tasks: T,
        locks: L,
        queue: RuntimeQueue,
        engine_ids: Vec<String>,
        preferred_engines: Vec<String>,
        fallback_engines: Vec<String>,
    ) -> Self {
        Self {
            tasks,
            summary_reader: None,
            locks,
            queue,
            engine_ids,
            preferred_engines,
            fallback_engines,
            now_millis: 0,
            clock: None,
            recent_error_source: is_failed,
            injected_error: Box::new(|| None as Option<RuntimeRecentError>),
        }
    }
}

impl<T, L, F, E> RuntimeStatusMonitor<T, L, F, E>
where
    F: Fn(TaskStatus) -> bool,
    E: Fn() -> Option<RuntimeRecentError> + Send + Sync + 'static,
{
    /// The persistent service can aggregate its task history in one storage snapshot.
    pub(crate) fn with_task_summary(mut self, reader: SummaryReader<T>) -> Self {
        self.summary_reader = Some(reader);
        self
    }

    async fn task_summary(&self) -> Result<TaskStatusSummary, RuntimeSnapshotError>
    where
        T: TaskRepository,
    {
        if let Some(read) = self.summary_reader {
            let selected: Vec<_> = TaskStatus::ALL
                .into_iter()
                .filter(|status| (self.recent_error_source)(*status))
                .collect();
            return read(&self.tasks, &selected)
                .await
                .map_err(RuntimeSnapshotError::from_storage);
        }
        let tasks = self
            .tasks
            .list()
            .await
            .map_err(RuntimeSnapshotError::from_storage)?;
        let mut summary = TaskStatusSummary::empty();
        for task in tasks {
            let index = summary
                .counts
                .iter()
                .position(|summary| summary.status == task.status)
                .ok_or_else(|| RuntimeSnapshotError::Corrupt {
                    reason: "task status outside the state machine".to_string(),
                })?;
            summary.counts[index].count += 1;
            let task_id = task.task_id.as_str();
            if task.status == TaskStatus::Running {
                summary.current_task_id = TaskStatusSummary::visible_id(task_id);
            }
            if (self.recent_error_source)(task.status)
                && summary
                    .recent_failed_at_millis
                    .is_none_or(|seen| task.updated_at_millis > seen)
            {
                summary.recent_failed_task_id = TaskStatusSummary::visible_id(task_id);
                summary.recent_failed_at_millis = Some(task.updated_at_millis);
            }
        }

        Ok(summary)
    }

    /// Selects statuses for the recent failure summary. The predicate should be pure.
    /// A storage reader evaluates it once per status, regardless of builder order.
    pub fn with_error_source(mut self, source: F) -> Self {
        self.recent_error_source = source;
        self
    }

    /// Injects a controlled recent error for monitoring tests.
    pub fn with_injected_error(mut self, error: E) -> Self {
        self.injected_error = error;
        self
    }

    /// Sets the clock used to identify currently valid resource leases.
    ///
    /// A clock supplied with [`Self::with_clock`] takes precedence over this fixed value.
    pub fn with_now_millis(mut self, now_millis: u64) -> Self {
        self.now_millis = now_millis;
        self
    }

    /// Injects the clock (epoch milliseconds) used to identify currently valid resource leases.
    ///
    /// Without a clock the monitor compares against a fixed value, which would report expired
    /// leases as held forever; production wiring must supply the system clock.
    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        self.clock = Some(clock);
        self
    }
}

#[async_trait]
impl<T, L, F, E> crate::contracts::ports::RuntimeMonitoring for RuntimeStatusMonitor<T, L, F, E>
where
    T: TaskRepository + Send + Sync,
    L: ResourceLockRepository + Send + Sync,
    F: Fn(TaskStatus) -> bool + Send + Sync,
    E: Fn() -> Option<RuntimeRecentError> + Send + Sync + 'static,
{
    async fn snapshot(&self) -> Result<RuntimeSnapshot, RuntimeSnapshotError> {
        let now_millis = self.clock.as_ref().map_or(self.now_millis, |clock| clock());
        let tasks = self.task_summary().await?;
        let mut resources: Vec<ResourceLeaseStatus> = self
            .locks
            .active_leases()
            .await
            .map_err(RuntimeSnapshotError::from_storage)?
            .into_iter()
            .filter(|lease| {
                lease.expires_at_millis > now_millis
                    && lease.key.len() <= 255
                    && lease.owner_task_id.len() <= 255
                    && lease.owner_attempt_id.len() <= 255
            })
            .map(|lease| ResourceLeaseStatus {
                key: sanitize_resource_key(&lease.key),
                owner_task_id: lease.owner_task_id,
                owner_attempt_id: lease.owner_attempt_id,
                expires_at_millis: lease.expires_at_millis,
            })
            .collect();

        resources.sort_by(|left, right| {
            (&left.key, &left.owner_task_id).cmp(&(&right.key, &right.owner_task_id))
        });
        let queue = RuntimeQueueSummary {
            pending_submissions: self.queue.pending_submissions(),
            queued: self.queue.queued(),
            running: self.queue.running(),
            held_resources: resources.len() as u64,
            capacity: self.queue.capacity(),
        };

        Ok(RuntimeSnapshot {
            tasks,
            queue,
            engines: EngineStatusSummary {
                registered: self.engine_ids.clone(),
                preferred: self.preferred_engines.clone(),
                fallback: self.fallback_engines.clone(),
            },
            resources,
            recent_error: (self.injected_error)(),
        })
    }
}

fn is_failed(status: TaskStatus) -> bool {
    status == TaskStatus::Failed
}

/// Replaces a caller-defined resource key with an opaque class.
///
/// Keys are free-form input and may carry credentials or prompt-like text, so the snapshot never
/// echoes them; only whether the key looked like a path is reported.
fn sanitize_resource_key(key: &str) -> String {
    if key.contains('/') || key.contains('\\') {
        "resource:path"
    } else {
        "resource:other"
    }
    .to_string()
}

/// Read-only view of the Background Track's in-process queue metrics.
#[derive(Clone, Debug)]
pub struct RuntimeQueue {
    state: Arc<dyn RuntimeQueueState + Send + Sync>,
}

impl RuntimeQueue {
    /// Creates a queue view over a shared scheduler state.
    pub fn new(state: Arc<dyn RuntimeQueueState + Send + Sync>) -> Self {
        Self { state }
    }

    fn pending_submissions(&self) -> u64 {
        self.state.pending_submissions()
    }

    fn queued(&self) -> u64 {
        self.state.queued()
    }

    fn running(&self) -> u64 {
        self.state.running()
    }

    fn capacity(&self) -> [u64; 3] {
        self.state.capacity()
    }
}

/// Queue metrics exposed to monitoring without Task inputs or runner payloads.
pub trait RuntimeQueueState: std::fmt::Debug {
    /// Number of accepted submissions not yet queued.
    fn pending_submissions(&self) -> u64;
    /// Number of queued Tasks.
    fn queued(&self) -> u64;
    /// Number of running Tasks.
    fn running(&self) -> u64;
    /// Worker capacity ordered as Express, Standard, Batch.
    fn capacity(&self) -> [u64; 3];
}

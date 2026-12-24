// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Runtime Watchdog service (spec section 17.6).

use std::sync::Arc;
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::json;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

use crate::contracts::errors::StorageError;
use crate::contracts::models::TaskStatus;
use crate::contracts::ports::{ApprovalRepository, TaskRepository, TaskTransition};
use crate::domain::task_fsm::is_allowed;

/// Observer of Watchdog timeouts.
///
/// It receives only the Task identity, so a transport subscriber never sees persistence payloads.
pub trait TaskTimeoutSink: Send + Sync {
    /// Reports one Task that the Watchdog has just moved to `Failed`.
    fn timed_out(&self, task_id: &str);
}

/// Periodically times out eligible Tasks through the Task state machine.
pub struct TaskWatchdog {
    repository: Arc<dyn TaskRepository>,
    interval: Duration,
    timeout: Duration,
    timeout_sink: Option<Arc<dyn TaskTimeoutSink>>,
    approvals: Option<Arc<dyn ApprovalRepository>>,
}

impl std::fmt::Debug for TaskWatchdog {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TaskWatchdog")
            .field("interval", &self.interval)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl TaskWatchdog {
    /// Creates a Watchdog with a fixed scan interval and task timeout.
    pub fn new(repository: Arc<dyn TaskRepository>, interval: Duration, timeout: Duration) -> Self {
        Self {
            repository,
            interval,
            timeout,
            timeout_sink: None,
            approvals: None,
        }
    }

    /// Observes every Task the Watchdog times out, by task id, after the transition commits.
    ///
    /// The sink receives only the identity, so a transport subscriber never sees persistence
    /// payloads.
    pub fn with_timeout_sink(mut self, sink: Arc<dyn TaskTimeoutSink>) -> Self {
        self.timeout_sink = Some(sink);
        self
    }

    /// Scan persisted approval deadlines even if the agent configuration changed on restart.
    pub(crate) fn with_approval_expiry(mut self, approvals: Arc<dyn ApprovalRepository>) -> Self {
        self.approvals = Some(approvals);
        self
    }

    /// Runs until cancellation, recording each scan failure without stopping the process.
    pub async fn run(&self, shutdown: CancellationToken) {
        let mut ticker = tokio::time::interval(self.interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        ticker.reset();
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = ticker.tick() => {
                    if let Err(error) = self.scan().await {
                        tracing::warn!(error = %map_storage_error(&error), "task watchdog scan failed");
                    }
                }
            }
        }
    }

    /// Times out every eligible stale Task once.
    pub async fn scan(&self) -> Result<Vec<crate::contracts::ports::TaskRecord>, StorageError> {
        let now_millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or_default();
        // Approval waits move to NeedsHumanCheck via their own compare-and-set. They must
        // never be reported as failed Running tasks through the watchdog timeout sink.
        if let Some(approvals) = &self.approvals {
            approvals.expire_overdue(now_millis).await?;
        }
        let mut timed_out = Vec::new();
        for task in self.repository.list().await? {
            if task.status != TaskStatus::Running {
                continue;
            }
            let elapsed_millis = now_millis.saturating_sub(task.updated_at_millis);
            if elapsed_millis < self.timeout.as_millis() as u64
                || !is_allowed(task.status, TaskStatus::Failed)
            {
                continue;
            }
            self.repository
                .commit_transition(TaskTransition {
                    task_id: task.task_id.clone(),
                    from: task.status,
                    to: TaskStatus::Failed,
                    event_kind: "task.timeout".to_string(),
                    event_payload: json!({ "task_id": task.task_id.as_str() }).to_string(),
                    outbox_event_id: format!("task-timeout-{}", task.task_id.as_str()),
                    outbox_topic: "task.lifecycle".to_string(),
                    timestamp_millis: now_millis,
                })
                .await?;
            if let Some(sink) = &self.timeout_sink {
                sink.timed_out(task.task_id.as_str());
            }
            timed_out.push(task);
        }
        Ok(timed_out)
    }
}

fn map_storage_error(error: &StorageError) -> String {
    match error {
        StorageError::Unavailable { reason } => reason.clone(),
        StorageError::Conflict { resource } => format!("write conflict on {resource}"),
        StorageError::NotFound { entity, id } => format!("{entity} {id} not found"),
        StorageError::Corrupt { reason } => reason.clone(),
        StorageError::PreconditionFailed { reason } => reason.clone(),
        StorageError::InvalidConfiguration { reason } => reason.clone(),
        StorageError::OperationReviewRejected { reason } => reason.clone(),
        StorageError::RetentionBindingConflict => "retention attempt binding conflict".to_string(),
    }
}

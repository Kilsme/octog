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
use crate::contracts::ports::{
    ApprovalRepository, TaskRecord, TaskRepository, TaskTransition, TaskTransitionOutcome,
    WatchdogRepository,
};
use crate::domain::task_fsm::is_allowed;

const PAGE_SIZE: usize = 128;

// Keep the public list-based constructor compatible. A paged source always
// couples candidate selection to a conditional write on the same repository.
enum WatchdogSource {
    List(Arc<dyn TaskRepository>),
    Paged(Arc<dyn WatchdogRepository>),
}

/// Observer of Watchdog timeouts.
///
/// It receives only the Task identity, so a transport subscriber never sees persistence payloads.
pub trait TaskTimeoutSink: Send + Sync {
    /// Reports one Task that the Watchdog has just moved to `Failed`.
    /// Return promptly. This synchronous callback runs after commit and the
    /// watchdog checks cancellation before starting the next transition.
    fn timed_out(&self, task_id: &str);
}

/// Periodically times out eligible Tasks through the Task state machine.
pub struct TaskWatchdog {
    source: WatchdogSource,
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
    ///
    /// By default each sweep loads the repository's entire task list. The persistent
    /// service installs a paged reader before starting the background loop.
    pub fn new(repository: Arc<dyn TaskRepository>, interval: Duration, timeout: Duration) -> Self {
        Self {
            source: WatchdogSource::List(repository),
            interval,
            timeout,
            timeout_sink: None,
            approvals: None,
        }
    }

    /// Use the persistent store's ordered range scan and atomic revalidation.
    pub(crate) fn paged(
        repository: Arc<dyn WatchdogRepository>,
        interval: Duration,
        timeout: Duration,
    ) -> Self {
        Self {
            source: WatchdogSource::Paged(repository),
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
                    self.scan_until_cancelled(&shutdown, |_| {}).await;
                }
            }
        }
    }

    /// Times out every eligible stale Task once and returns all pre-transition records.
    ///
    /// The returned vector has no size cap and uses O(number of timed-out tasks)
    /// memory. The persistent background service uses [`Self::run`] to process
    /// one page at a time without collecting results. Repositories without a
    /// paged reader still supply the entire list of tasks to either entry point.
    /// Approval expiry and task timeouts commit independently. A failed scan can
    /// still deliver committed timeouts to the sink. If both fail, both errors
    /// are logged and the task timeout error is returned.
    pub async fn scan(&self) -> Result<Vec<TaskRecord>, StorageError> {
        let mut timed_out = Vec::new();
        let outcome = self
            .scan_until_cancelled(&CancellationToken::new(), |task| timed_out.push(task))
            .await;
        outcome.tasks?;
        outcome.approvals?;
        Ok(timed_out)
    }

    // Only explicit scan callers collect results. With a paged reader a sweep retains one page.
    async fn scan_until_cancelled(
        &self,
        shutdown: &CancellationToken,
        on_timeout: impl FnMut(TaskRecord),
    ) -> ScanOutcome {
        let now_millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or_default();
        // A failed approval transaction must not starve unrelated running tasks.
        let approvals = match &self.approvals {
            Some(store) if !shutdown.is_cancelled() => {
                store.expire_overdue(now_millis).await.map(|_| ())
            }
            _ => Ok(()),
        };
        if let Err(error) = &approvals {
            tracing::warn!(error = %map_storage_error(error), "watchdog approval expiry scan failed");
        }
        let tasks = self.scan_running(shutdown, now_millis, on_timeout).await;
        if let Err(error) = &tasks {
            tracing::warn!(error = %map_storage_error(error), "task watchdog scan failed");
        }
        ScanOutcome { approvals, tasks }
    }

    async fn scan_running(
        &self,
        shutdown: &CancellationToken,
        now_millis: u64,
        mut on_timeout: impl FnMut(TaskRecord),
    ) -> Result<(), StorageError> {
        let timeout = u64::try_from(self.timeout.as_millis()).unwrap_or(u64::MAX);
        let cutoff = match timeout {
            0 => u64::MAX,
            _ => match now_millis.checked_sub(timeout) {
                Some(value) => value,
                None => return Ok(()),
            },
        };
        let mut after = None;
        let mut blocked_executing = 0_u64;
        let mut blocked_unreviewed = 0_u64;
        'pages: while !shutdown.is_cancelled() {
            let page = match &self.source {
                WatchdogSource::Paged(store) => {
                    store.stale_page(cutoff, after.as_ref(), PAGE_SIZE).await?
                }
                WatchdogSource::List(store) => store.list().await?,
            };
            let has_more =
                matches!(self.source, WatchdogSource::Paged(_)) && page.len() == PAGE_SIZE;
            if has_more {
                after = page.last().cloned();
            }
            for task in page {
                // Never interrupt the transition between its commit and notification.
                if shutdown.is_cancelled() {
                    break 'pages;
                }
                if task.status != TaskStatus::Running
                    || task.updated_at_millis > cutoff
                    || !is_allowed(task.status, TaskStatus::Failed)
                {
                    continue;
                }
                let transition = TaskTransition {
                    task_id: task.task_id.clone(),
                    from: task.status,
                    to: TaskStatus::Failed,
                    event_kind: "task.timeout".to_string(),
                    event_payload: json!({ "task_id": task.task_id.as_str() }).to_string(),
                    outbox_event_id: format!("task-timeout-{}", task.task_id.as_str()),
                    outbox_topic: "task.lifecycle".to_string(),
                    timestamp_millis: now_millis,
                };
                let outcome = match &self.source {
                    WatchdogSource::Paged(store) => {
                        store
                            .try_timeout(transition, task.updated_at_millis, cutoff)
                            .await?
                    }
                    WatchdogSource::List(store) => {
                        TaskTransitionOutcome::Committed(store.commit_transition(transition).await?)
                    }
                };
                match outcome {
                    TaskTransitionOutcome::Committed(_) => {
                        if let Some(sink) = &self.timeout_sink {
                            sink.timed_out(task.task_id.as_str());
                        }
                        on_timeout(task);
                    }
                    TaskTransitionOutcome::Stale => {}
                    TaskTransitionOutcome::BlockedByExecuting => blocked_executing += 1,
                    TaskTransitionOutcome::BlockedByUnreviewedUnknown => blocked_unreviewed += 1,
                }
            }
            if !has_more {
                break;
            }
        }
        // Report persistent guards without logging identifiers or flooding the
        // subscriber with a warning for every protected row on every page.
        if blocked_executing != 0 || blocked_unreviewed != 0 {
            tracing::warn!(
                blocked_executing,
                blocked_unreviewed,
                "operation guards blocked task timeouts"
            );
        }
        Ok(())
    }
}

struct ScanOutcome {
    approvals: Result<(), StorageError>,
    tasks: Result<(), StorageError>,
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

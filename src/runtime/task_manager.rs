// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Runtime task management use cases (Phase 6).

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;

use crate::contracts::errors::{StorageError, TaskError};
use crate::contracts::models::{TaskId, TaskStatus};
use crate::contracts::ports::{
    CreateTaskRequest, TaskManagement, TaskRecord, TaskRepository, TaskTransition,
};
use crate::domain::task_fsm::is_allowed;

/// The persistent service delegates cancellation to the same tree owner as sys_cancel_task.
#[async_trait]
pub(crate) trait TaskCancellation: Send + Sync {
    async fn cancel_managed(&self, request: TaskTransition) -> Result<TaskStatus, StorageError>;
}

/// Runtime task management API shared by HTTP and monitoring consumers.
#[derive(Clone)]
pub struct TaskManager {
    repository: Arc<dyn TaskRepository>,
    cancellation: Option<Arc<dyn TaskCancellation>>,
}

impl std::fmt::Debug for TaskManager {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TaskManager")
            .finish_non_exhaustive()
    }
}

impl TaskManager {
    /// Creates a manager over the task persistence boundary.
    pub fn new(repository: Arc<dyn TaskRepository>) -> Self {
        Self {
            repository,
            cancellation: None,
        }
    }

    pub(crate) fn with_cancellation(mut self, cancellation: Arc<dyn TaskCancellation>) -> Self {
        self.cancellation = Some(cancellation);
        self
    }

    /// Creates and persists a Task.
    ///
    /// The initial status is restricted to `Created` until task execution wiring exists.
    /// This is the runtime's management contract, not a storage escape hatch for arbitrary
    /// status writes.
    pub async fn create(
        &self,
        task_id: TaskId,
        created_at_millis: u64,
    ) -> Result<TaskRecord, TaskError> {
        validate_task_id(&task_id)?;
        validate_timestamp(created_at_millis)?;

        self.repository
            .create(CreateTaskRequest {
                task_id,
                status: TaskStatus::Created,
                created_at_millis,
            })
            .await
            .map_err(TaskError::from)
    }

    /// Lists persisted Tasks.
    pub async fn list(&self) -> Result<Vec<TaskRecord>, TaskError> {
        self.repository.list().await.map_err(TaskError::from)
    }

    /// Loads one persisted Task.
    pub async fn get(&self, task_id: &TaskId) -> Result<TaskRecord, TaskError> {
        validate_task_id(task_id)?;
        self.repository.get(task_id).await.map_err(TaskError::from)
    }

    /// Cancels a Task through its authoritative state machine.
    ///
    /// The repository performs a conditional `from` -> `to` update, so a concurrent status
    /// change returns an explicit conflict instead of overwriting the newer lifecycle state.
    pub async fn cancel(
        &self,
        task_id: &TaskId,
        cancelled_at_millis: u64,
    ) -> Result<TaskRecord, TaskError> {
        validate_task_id(task_id)?;
        validate_timestamp(cancelled_at_millis)?;
        let task = self.get(task_id).await?;
        if !is_allowed(task.status, TaskStatus::Cancelled) {
            return Err(TaskError::IllegalTransition {
                from: task.status.as_str(),
                to: TaskStatus::Cancelled.as_str(),
            });
        }

        let request = TaskTransition {
            task_id: task_id.clone(),
            from: task.status,
            to: TaskStatus::Cancelled,
            event_kind: "task.cancelled".to_string(),
            event_payload: json!({ "task_id": task_id.as_str() }).to_string(),
            outbox_event_id: format!("task-cancelled-{}", task_id.as_str()),
            outbox_topic: "task.lifecycle".to_string(),
            timestamp_millis: cancelled_at_millis,
        };
        let status = if let Some(cancellation) = &self.cancellation {
            cancellation.cancel_managed(request).await?
        } else {
            self.repository.commit_transition(request).await?;
            TaskStatus::Cancelled
        };
        Ok(TaskRecord {
            task_id: task_id.clone(),
            status,
            created_at_millis: task.created_at_millis,
            updated_at_millis: cancelled_at_millis,
        })
    }
}

#[async_trait]
impl TaskManagement for TaskManager {
    async fn create_task(
        &self,
        task_id: TaskId,
        created_at_millis: u64,
    ) -> Result<TaskRecord, TaskError> {
        self.create(task_id, created_at_millis).await
    }

    async fn list_tasks(&self) -> Result<Vec<TaskRecord>, TaskError> {
        self.list().await
    }

    async fn get_task(&self, task_id: &TaskId) -> Result<TaskRecord, TaskError> {
        self.get(task_id).await
    }

    async fn cancel_task(
        &self,
        task_id: &TaskId,
        cancelled_at_millis: u64,
    ) -> Result<TaskRecord, TaskError> {
        self.cancel(task_id, cancelled_at_millis).await
    }
}

fn validate_task_id(task_id: &TaskId) -> Result<(), TaskError> {
    let value = task_id.as_str();
    if !task_id.is_valid() {
        // The specified pattern cannot distinguish an empty value in its shape alone, so the
        // message reports both the rule and the offending length without echoing the value.
        let invalid_reason = if value.is_empty() {
            "task_id must not be empty".to_string()
        } else if value.len() > TaskId::MAX_BYTES {
            format!("task_id must not exceed 255 bytes; got {}", value.len())
        } else {
            "task_id must match ^[A-Za-z0-9][A-Za-z0-9._-]{0,254}$ and must not contain __"
                .to_string()
        };
        return Err(TaskError::InvalidRequest {
            reason: invalid_reason,
        });
    }
    Ok(())
}

fn validate_timestamp(timestamp_millis: u64) -> Result<(), TaskError> {
    if timestamp_millis == 0 || timestamp_millis > i64::MAX as u64 {
        return Err(TaskError::InvalidRequest {
            reason: "timestamp_millis must be between 1 and i64::MAX".to_string(),
        });
    }
    Ok(())
}

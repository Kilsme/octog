// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Sanitized runtime status monitoring contracts (spec section 17.6).

use serde::{Deserialize, Serialize};

use crate::contracts::errors::StorageError;
use crate::contracts::models::TaskStatus;

/// One resource lease visible to runtime monitoring.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceLeaseStatus {
    /// Resource key supplied by the owning Task.
    pub key: String,
    /// Owning Task identity.
    pub owner_task_id: String,
    /// Owning Attempt identity.
    pub owner_attempt_id: String,
    /// Epoch-millisecond expiry.
    pub expires_at_millis: u64,
}

/// Task lifecycle counts plus the current and most recently failed Task identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskStatusSummary {
    /// Number of Tasks in each lifecycle status.
    pub counts: Vec<TaskStatusCount>,
    /// Current Task identity, when the runtime has one.
    pub current_task_id: Option<String>,
    /// Most recently failed Task identity, when one exists.
    pub recent_failed_task_id: Option<String>,
    /// Epoch-millisecond update time of that failed Task.
    pub recent_failed_at_millis: Option<u64>,
}

impl TaskStatusSummary {
    /// Count legacy tasks without publishing an oversized or truncated identity.
    pub(crate) fn visible_id(id: &str) -> Option<String> {
        // The monitoring response is bounded even for IDs predating spec §8.0.
        const MAX_VISIBLE_ID_BYTES: usize = 255;
        (id.len() <= MAX_VISIBLE_ID_BYTES).then(|| id.to_owned())
    }

    /// Keep zero-count states and their order identical for every monitoring source.
    pub(crate) fn empty() -> Self {
        Self {
            counts: TaskStatus::ALL
                .into_iter()
                .map(|status| TaskStatusCount { status, count: 0 })
                .collect(),
            current_task_id: None,
            recent_failed_task_id: None,
            recent_failed_at_millis: None,
        }
    }
}

/// Number of Tasks in one lifecycle status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskStatusCount {
    /// Stable lifecycle status.
    pub status: TaskStatus,
    /// Number of persisted Tasks.
    pub count: u64,
}

/// Queue and execution concurrency metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeQueueSummary {
    /// Tasks accepted but not yet placed in the scheduler queue.
    pub pending_submissions: u64,
    /// Tasks waiting to run.
    pub queued: u64,
    /// Tasks currently executing.
    pub running: u64,
    /// Number of distinct resources held by executing Tasks.
    pub held_resources: u64,
    /// Worker capacity ordered as Express, Standard, Batch.
    pub capacity: [u64; 3],
}

/// Registered and configured Engine identities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineStatusSummary {
    /// Stable registered Engine identifiers.
    pub registered: Vec<String>,
    /// Engine preferred by each Track's configuration.
    pub preferred: Vec<String>,
    /// Engine configured as each Track's fallback, when enabled.
    pub fallback: Vec<String>,
}

/// A recent failure without Task input, model output, credentials or paths.
///
/// Callers supply already-sanitized diagnostics; this DTO is not a sanitization utility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeRecentError {
    /// Stable failure source.
    pub source: String,
    /// Stable failure classification.
    pub kind: String,
    /// Sanitized human-readable diagnosis.
    pub message: String,
    /// Epoch-millisecond observation time.
    pub observed_at_millis: u64,
}

/// A sanitized, internally consistent point-in-time runtime status snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeSnapshot {
    /// Task lifecycle summary.
    pub tasks: TaskStatusSummary,
    /// Queue and runtime metrics.
    pub queue: RuntimeQueueSummary,
    /// Engine identities and routing state.
    pub engines: EngineStatusSummary,
    /// Active durable resource leases.
    pub resources: Vec<ResourceLeaseStatus>,
    /// Most recent error, when one has been observed.
    pub recent_error: Option<RuntimeRecentError>,
}

/// Failure to assemble a runtime snapshot.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RuntimeSnapshotError {
    /// A source repository could not answer safely.
    #[error("monitoring source unavailable: {reason}")]
    Unavailable {
        /// Sanitized failure reason.
        reason: String,
    },
    /// A persisted record could not be interpreted.
    #[error("monitoring data corrupt: {reason}")]
    Corrupt {
        /// Sanitized failure reason.
        reason: String,
    },
}

impl RuntimeSnapshotError {
    /// Maps a storage failure without copying lower-level diagnostics.
    pub fn from_storage(error: StorageError) -> Self {
        match error {
            StorageError::Corrupt { .. } => Self::Corrupt {
                reason: "monitoring record corrupt".to_string(),
            },
            _ => Self::Unavailable {
                reason: "monitoring source unavailable".to_string(),
            },
        }
    }
}

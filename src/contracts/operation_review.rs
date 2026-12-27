// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! The scope an authorized host must verify before submitting evidence (RFC 0095).

use super::errors::StorageError;
use super::models::{AttemptId, OperationId, TaskId};

/// Persisted identity of one operation. The caller cannot supply its ownership.
#[derive(Clone, PartialEq, Eq)]
pub struct ReviewTarget {
    /// Operation selected by the grant.
    pub operation_id: OperationId,
    /// Task to transition.
    pub task_id: TaskId,
    /// Attempt that issued the call.
    pub attempt_id: AttemptId,
    /// Tool recorded when the operation started.
    pub tool_name: String,
    /// Digest of the original arguments.
    pub args_hash: String,
}

/// Single-operation projection for a trusted host. A read grants no write authority.
#[async_trait::async_trait]
pub trait ReviewTargetLookup: Send + Sync {
    /// Returns the persisted target, or `None` when the operation does not exist.
    async fn lookup(
        &self,
        operation_id: &OperationId,
    ) -> Result<Option<ReviewTarget>, StorageError>;
}

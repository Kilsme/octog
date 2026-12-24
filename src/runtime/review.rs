// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Review coordination over immutable snapshots (RFC 0006 §2.6 item 2, D7; C-13 / C-15).
//!
//! The coordinator never merges and never exposes a merge tool. It (1) takes a detached
//! snapshot of an implementer's worktree, (2) lets a reviewer work in that snapshot, (3)
//! binds the reviewer's result to `(snapshot_id, commit_sha, diff_digest, reviewer_engine_id,
//! vendor)` and refuses a result that does not match the snapshot, and (4) applies the
//! verdict only while the implementer's worktree still equals the snapshot. A reviewer on the
//! same model vendor as the implementer needs an explicit operator release (C-15).

use std::sync::Arc;

use crate::contracts::models::TaskId;
use crate::contracts::orchestration::{
    ReviewRefusal, ReviewResult, ReviewSnapshot, ReviewSnapshotRepository, ReviewSnapshots,
};

/// Coordinates snapshots, results and the vendor rule.
pub struct ReviewCoordinator<S, R> {
    snapshots: Arc<S>,
    results: Arc<R>,
}

impl<S, R> ReviewCoordinator<S, R> {
    /// Builds a coordinator over the snapshot Port and the snapshot repository.
    pub fn new(snapshots: Arc<S>, results: Arc<R>) -> Self {
        Self { snapshots, results }
    }
}

/// Why a review could not be completed.
#[derive(Debug, thiserror::Error)]
pub enum ReviewError {
    /// Persistence failed.
    #[error(transparent)]
    Storage(#[from] crate::contracts::errors::StorageError),
    /// The result was refused by the review rules.
    #[error(transparent)]
    Refused(#[from] ReviewRefusal),
}

impl<S, R> ReviewCoordinator<S, R>
where
    S: ReviewSnapshots,
    R: ReviewSnapshotRepository,
{
    /// Takes a detached snapshot of `task_id`'s worktree and records it.
    pub async fn snapshot(
        &self,
        task_id: &TaskId,
        workdir: &str,
        base: &str,
    ) -> Result<ReviewSnapshot, ReviewError> {
        let snapshot = self
            .snapshots
            .snapshot(task_id, workdir, base)
            .await
            .map_err(ReviewError::Storage)?;
        self.results
            .create(snapshot.clone())
            .await
            .map_err(ReviewError::Storage)?;
        Ok(snapshot)
    }

    /// Binds a reviewer's result to its snapshot after the identity and vendor checks.
    ///
    /// Enforcement order: the snapshot must exist, the result must describe exactly the
    /// snapshot's `(commit_sha, diff_digest)` — a result for an older or newer version is
    /// `StaleResult` and is never applied — and a reviewer on the implementer's model vendor
    /// needs `operator_release` to name the operator who released the warning. The binding is
    /// persisted only when every check passes, so an audit row never exists for a refused result.
    pub async fn bind(
        &self,
        result: ReviewResult,
        operator_release: Option<&str>,
    ) -> Result<(), ReviewError> {
        let snapshot = self
            .results
            .get(&result.snapshot_id)
            .await
            .map_err(ReviewError::Storage)?
            .ok_or_else(|| ReviewRefusal::UnknownSnapshot(result.snapshot_id.clone()))?;
        if snapshot.commit_sha != result.commit_sha || snapshot.diff_digest != result.diff_digest {
            return Err(ReviewRefusal::StaleResult {
                snapshot_id: snapshot.snapshot_id,
            }
            .into());
        }
        // D7: cross-vendor review uses the model vendor. An undeclared vendor on either side
        // is not "the same vendor" — the rule fires only when both name the same one.
        let release = match (&snapshot.implementer_vendor, &result.reviewer_vendor) {
            (Some(implementer), Some(reviewer)) if implementer == reviewer => {
                let by = operator_release.ok_or_else(|| ReviewRefusal::VendorReleaseRequired {
                    vendor: reviewer.clone(),
                })?;
                Some(by.to_string())
            }
            _ => None,
        };
        let mut result = result;
        result.vendor_release_by = release;
        self.results
            .bind(result)
            .await
            .map_err(ReviewError::Refused)
    }

    /// The result bound to one snapshot, when there is one.
    pub async fn results_of(&self, snapshot_id: &str) -> Result<Option<ReviewResult>, ReviewError> {
        self.results
            .result_of(snapshot_id)
            .await
            .map_err(ReviewError::Storage)
    }

    /// Applies the bound verdict to `task_id`'s worktree.
    ///
    /// Enforcement point: the implementer's `HEAD` must still equal the snapshot's commit.
    /// Edits made after the snapshot mean the result is about a version that no longer exists
    /// as the current one, so the verdict is not applied (`ImplementerMovedOn`).
    pub async fn apply(&self, snapshot_id: &str, workdir: &str) -> Result<bool, ReviewError> {
        let snapshot = self
            .results
            .get(snapshot_id)
            .await
            .map_err(ReviewError::Storage)?
            .ok_or_else(|| ReviewRefusal::UnknownSnapshot(snapshot_id.to_string()))?;
        let Some(result) = self
            .results
            .result_of(snapshot_id)
            .await
            .map_err(ReviewError::Storage)?
        else {
            return Err(ReviewRefusal::UnknownSnapshot(snapshot_id.to_string()).into());
        };
        if result.snapshot_id != snapshot.snapshot_id
            || result.commit_sha != snapshot.commit_sha
            || result.diff_digest != snapshot.diff_digest
        {
            return Err(ReviewRefusal::StaleResult {
                snapshot_id: snapshot.snapshot_id,
            }
            .into());
        }
        let head = self
            .snapshots
            .head_of(workdir)
            .await
            .map_err(ReviewError::Storage)?;
        if head != snapshot.commit_sha {
            return Err(ReviewRefusal::ImplementerMovedOn(snapshot.snapshot_id).into());
        }
        Ok(result.accepted)
    }
}

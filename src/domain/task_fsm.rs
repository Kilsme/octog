// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Task state machine (spec §8).
//!
//! This is the **only** authoritative implementation of Task transitions: every status change
//! must go through [`TaskStateMachine::transition`], illegal transitions return
//! [`TaskError::IllegalTransition`], and nothing else may assign the status directly.
//!
//! Two rules that are easy to get wrong:
//!
//! - `Running -> Queued` is **not legal**. Going back to the queue is only possible through an
//!   explicit decision path from `WaitingApproval` or `NeedsHumanCheck`.
//! - `WaitingApproval -> Running` is **not legal** either: an approved Task returns to `Queued`
//!   and waits for the scheduler, which re-acquires the locks and re-runs the startup checks
//!   (spec §8.1). The approval handler never starts a Task by itself.
//! - `NeedsHumanCheck` is not terminal but has no direct edge to `Running`: when a human
//!   decides to resume, the Task must first return to `Queued` and redo resource acquisition
//!   and workspace validation (§8.3).
//! - `WaitingChildren` is a parked state (RFC 0006 §2.1): it releases the parent's locks on
//!   entry and leaves only through the coalesced wake (`Queued`), the cancel cascade
//!   (`Cancelled`) or a wait timeout / reconciliation anomaly (`NeedsHumanCheck`). It never
//!   completes directly and has no human-resume edge of its own.

use crate::contracts::errors::TaskError;
use crate::contracts::models::TaskStatus;

/// Every transition allowed by spec §8.2.
///
/// Must stay consistent with [`is_allowed`]; the tests compare the two entry by entry.
pub const LEGAL_TRANSITIONS: [(TaskStatus, TaskStatus); 18] = [
    (TaskStatus::Created, TaskStatus::Queued),
    (TaskStatus::Created, TaskStatus::Cancelled),
    (TaskStatus::Queued, TaskStatus::Running),
    (TaskStatus::Queued, TaskStatus::Cancelled),
    (TaskStatus::Running, TaskStatus::WaitingApproval),
    (TaskStatus::Running, TaskStatus::Completed),
    (TaskStatus::Running, TaskStatus::Failed),
    (TaskStatus::Running, TaskStatus::Cancelled),
    (TaskStatus::Running, TaskStatus::NeedsHumanCheck),
    (TaskStatus::Running, TaskStatus::WaitingChildren),
    (TaskStatus::WaitingChildren, TaskStatus::Queued),
    (TaskStatus::WaitingChildren, TaskStatus::Cancelled),
    (TaskStatus::WaitingChildren, TaskStatus::NeedsHumanCheck),
    (TaskStatus::WaitingApproval, TaskStatus::Queued),
    (TaskStatus::WaitingApproval, TaskStatus::NeedsHumanCheck),
    (TaskStatus::WaitingApproval, TaskStatus::Cancelled),
    (TaskStatus::NeedsHumanCheck, TaskStatus::Queued),
    (TaskStatus::NeedsHumanCheck, TaskStatus::Cancelled),
];

/// Returns whether `from -> to` is a legal transition.
///
/// Legal edges come only from the transition table in spec §8.2; every other combination
/// (including self-transitions, edges out of terminal statuses, and skipped steps) is rejected.
pub const fn is_allowed(from: TaskStatus, to: TaskStatus) -> bool {
    use TaskStatus::{
        Cancelled, Completed, Created, Failed, NeedsHumanCheck, Queued, Running, WaitingApproval,
        WaitingChildren,
    };

    matches!(
        (from, to),
        (Created, Queued)
            | (Created, Cancelled)
            | (Queued, Running)
            | (Queued, Cancelled)
            | (Running, WaitingApproval)
            | (Running, Completed)
            | (Running, Failed)
            | (Running, Cancelled)
            | (Running, NeedsHumanCheck)
            | (Running, WaitingChildren)
            | (WaitingChildren, Queued)
            | (WaitingChildren, Cancelled)
            | (WaitingChildren, NeedsHumanCheck)
            | (WaitingApproval, Queued)
            | (WaitingApproval, NeedsHumanCheck)
            | (WaitingApproval, Cancelled)
            | (NeedsHumanCheck, Queued)
            | (NeedsHumanCheck, Cancelled)
    )
}

/// RFC 0006 §2.4 additionally requires suspending an already woken parent
/// when a descendant cannot be confirmed stopped. The caller must verify the
/// descendant's suspension in the same transaction as the cancellation.
pub(crate) const fn allows_cancel_suspension(from: TaskStatus, has_suspended_child: bool) -> bool {
    is_allowed(from, TaskStatus::NeedsHumanCheck)
        || (matches!(from, TaskStatus::Queued) && has_suspended_child)
}

/// State machine holding the current status of a Task.
///
/// It stores the status only; it holds neither the Task identifier nor a persistence handle,
/// because identity and transaction boundaries belong to the aggregate above, while status
/// legality belongs here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskStateMachine {
    status: TaskStatus,
}

impl TaskStateMachine {
    /// Creates a new state machine in `Created`.
    pub const fn new() -> Self {
        Self {
            status: TaskStatus::Created,
        }
    }

    /// Restores a machine from an existing status (for rebuilding after a crash; history is
    /// not validated).
    pub const fn from_status(status: TaskStatus) -> Self {
        Self { status }
    }

    /// Current status.
    pub const fn status(&self) -> TaskStatus {
        self.status
    }

    /// Whether the current status may transition to `to`.
    pub const fn can_transition(&self, to: TaskStatus) -> bool {
        is_allowed(self.status, to)
    }

    /// All legal successors of the current status, for the scheduler and tests.
    pub fn allowed_next(&self) -> Vec<TaskStatus> {
        TaskStatus::ALL
            .into_iter()
            .filter(|to| is_allowed(self.status, *to))
            .collect()
    }

    /// Performs one transition.
    ///
    /// Returns the new status on success. An illegal transition leaves the internal status
    /// untouched and returns [`TaskError::IllegalTransition`].
    pub fn transition(&mut self, to: TaskStatus) -> Result<TaskStatus, TaskError> {
        if !is_allowed(self.status, to) {
            return Err(TaskError::IllegalTransition {
                from: self.status.as_str(),
                to: to.as_str(),
            });
        }

        self.status = to;
        Ok(self.status)
    }
}

impl Default for TaskStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Resource-lock manager (spec section 9).

use tokio_util::sync::CancellationToken;

use crate::contracts::errors::LockError;
use crate::contracts::models::{AttemptId, TaskId, TaskStatus};
use crate::contracts::ports::{ResourceLeaseRequest, ResourceLockRepository};

/// Configured lease defaults (spec section 9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceLockPolicy {
    /// Lease TTL in milliseconds.
    pub ttl_millis: u64,
    /// Delay between renewal attempts; must be less than the TTL.
    pub renewal_interval_millis: u64,
}

impl Default for ResourceLockPolicy {
    fn default() -> Self {
        Self {
            ttl_millis: 120_000,
            renewal_interval_millis: 40_000,
        }
    }
}

impl ResourceLockPolicy {
    /// Rejects a renewal interval that can outlive the lease.
    pub fn validate(self) -> Result<(), LockError> {
        if self.renewal_interval_millis < self.ttl_millis {
            Ok(())
        } else {
            Err(LockError::NotOwner {
                task_id: "policy".to_string(),
                key: "renewal interval must be less than the lock TTL".to_string(),
            })
        }
    }
}

/// Coordinates durable lock ownership and cancellation-aware renewal.
#[derive(Debug)]
pub struct ResourceArbiter<R> {
    repository: R,
    policy: ResourceLockPolicy,
}

impl<R: ResourceLockRepository + Send + Sync> ResourceArbiter<R> {
    /// Creates a manager with the supplied repository and policy.
    pub fn new(repository: R, policy: ResourceLockPolicy) -> Self {
        Self { repository, policy }
    }

    /// Acquires the requested resources with no partial ownership retained on failure.
    pub async fn acquire(
        &self,
        task_id: TaskId,
        attempt_id: AttemptId,
        keys: Vec<String>,
        now_millis: u64,
    ) -> Result<(), LockError> {
        self.policy.validate()?;
        self.repository
            .acquire_all(ResourceLeaseRequest {
                task_id,
                attempt_id,
                keys,
                now_millis,
                expires_at_millis: now_millis
                    .checked_add(self.policy.ttl_millis)
                    .ok_or(LockError::InvalidLeaseTime)?,
            })
            .await
            .map(|_| ())
    }

    /// Acquires locks after a bounded, cancellable wait.
    ///
    /// Each attempt is all-or-nothing, so a cancelled or timed-out wait never holds partial
    /// locks and never releases anything: leases the Task already held are left untouched.
    /// Advance the initial epoch time by the monotonic wait on every retry.
    /// A successful retry receives a full lease even after a long wait.
    /// Cancellation is reported as [`LockError::Cancelled`] and an elapsed budget as
    /// [`LockError::Timeout`].
    pub async fn acquire_with_wait(
        &self,
        task_id: TaskId,
        attempt_id: AttemptId,
        keys: Vec<String>,
        now_millis: u64,
        wait_timeout_millis: u64,
        cancellation: CancellationToken,
    ) -> Result<(), LockError> {
        if cancellation.is_cancelled() {
            return Err(LockError::Cancelled {
                task_id: task_id.to_string(),
            });
        }
        let started = tokio::time::Instant::now();
        let budget = std::time::Duration::from_millis(wait_timeout_millis);
        let deadline = started + budget;
        loop {
            // A retry that would start after the budget must not be attempted.
            if wait_timeout_millis != 0 && tokio::time::Instant::now() >= deadline {
                return Err(LockError::Timeout {
                    count: keys.len(),
                    millis: wait_timeout_millis,
                });
            }
            let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            match self
                .acquire(
                    task_id.clone(),
                    attempt_id.clone(),
                    keys.clone(),
                    now_millis.saturating_add(elapsed),
                )
                .await
            {
                Ok(()) => return Ok(()),
                Err(conflict @ LockError::Conflict { .. }) => {
                    if cancellation.is_cancelled() {
                        return Err(LockError::Cancelled {
                            task_id: task_id.to_string(),
                        });
                    }
                    // A zero budget never waits, so the holder is the answer, not a timeout.
                    if wait_timeout_millis == 0 {
                        return Err(conflict);
                    }
                    let now = tokio::time::Instant::now();
                    if now >= deadline {
                        return Err(LockError::Timeout {
                            count: keys.len(),
                            millis: wait_timeout_millis,
                        });
                    }
                    let remaining = deadline - now;
                    tokio::select! {
                        _ = cancellation.cancelled() => {
                            return Err(LockError::Cancelled {
                                task_id: task_id.to_string(),
                            });
                        }
                        _ = tokio::time::sleep(std::time::Duration::from_millis(
                            self.policy.renewal_interval_millis.clamp(1, 1_000),
                        )
                        .min(remaining)) => {}
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Releases every lock owned by the Task's Attempt.
    pub async fn release_all(
        &self,
        task_id: &TaskId,
        attempt_id: &AttemptId,
    ) -> Result<usize, LockError> {
        self.repository.release_all(task_id, attempt_id).await
    }

    /// Releases every lock owned by the Task's Attempt only while it still has one of `statuses`,
    /// fenced inside the repository's write transaction.
    pub async fn release_all_if_status(
        &self,
        task_id: &TaskId,
        attempt_id: &AttemptId,
        statuses: &[TaskStatus],
    ) -> Result<usize, LockError> {
        self.repository
            .release_all_if_status(task_id, attempt_id, statuses)
            .await
    }

    /// Returns the resource keys the Task's Attempt currently holds and that have not expired at
    /// `now_millis`, in stable key order.
    ///
    /// Read-only: nothing is acquired or released. The Port leaves expiry to the caller, so
    /// this is where `expires_at_millis` is compared; an expired lease is not "held".
    pub async fn held_keys(
        &self,
        task_id: &TaskId,
        attempt_id: &AttemptId,
        now_millis: u64,
    ) -> Result<Vec<String>, crate::contracts::errors::StorageError> {
        let mut keys: Vec<String> = self
            .repository
            .active_leases()
            .await?
            .into_iter()
            .filter(|lease| {
                lease.owner_task_id == task_id.as_str()
                    && lease.owner_attempt_id == attempt_id.as_str()
                    && lease.expires_at_millis > now_millis
            })
            .map(|lease| lease.key)
            .collect();
        keys.sort();
        Ok(keys)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::errors::StorageError;
    use crate::contracts::ports::{ResourceLease, ResourceLeaseStatus, ResourceLockRepository};
    use async_trait::async_trait;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MemoryLocks {
        leases: Mutex<Vec<(String, String, String, u64)>>,
    }

    #[async_trait]
    impl ResourceLockRepository for MemoryLocks {
        async fn acquire_all(
            &self,
            request: ResourceLeaseRequest,
        ) -> Result<Vec<ResourceLease>, LockError> {
            let mut leases = self.leases.lock().expect("lock leases");
            leases.retain(|&(_, _, _, expires_at)| expires_at > request.now_millis);
            if leases.iter().any(|(key, owner, attempt, _)| {
                request.keys.contains(key)
                    && (owner != request.task_id.as_str() || attempt != request.attempt_id.as_str())
            }) {
                return Err(LockError::Conflict {
                    key: "resource".to_string(),
                    owner: "other".to_string(),
                });
            }
            for key in request.keys {
                leases.push((
                    key,
                    request.task_id.to_string(),
                    request.attempt_id.to_string(),
                    request.expires_at_millis,
                ));
            }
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

        async fn active_leases(&self) -> Result<Vec<ResourceLeaseStatus>, StorageError> {
            Ok(Vec::new())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_acquirer_observes_expiry_and_receives_the_full_ttl() {
        let manager = ResourceArbiter::new(
            MemoryLocks::default(),
            ResourceLockPolicy {
                ttl_millis: 100,
                renewal_interval_millis: 20,
            },
        );
        manager
            .acquire(
                TaskId::new("task"),
                AttemptId::new("first"),
                vec!["key".into()],
                1000,
            )
            .await
            .unwrap();
        manager
            .acquire_with_wait(
                TaskId::new("task"),
                AttemptId::new("second"),
                vec!["key".into()],
                1000,
                500,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let leases = manager.repository.leases.lock().unwrap();
        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].2, "second");
        assert_eq!(leases[0].3, 1200);
    }

    /// Every acquisition conflicts, but only after outlasting the caller's wait budget.
    #[derive(Default)]
    struct SlowConflictLocks {
        attempts: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl ResourceLockRepository for SlowConflictLocks {
        async fn acquire_all(
            &self,
            _request: ResourceLeaseRequest,
        ) -> Result<Vec<ResourceLease>, LockError> {
            self.attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            Err(LockError::Conflict {
                key: "resource".to_string(),
                owner: "other".to_string(),
            })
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

        async fn active_leases(&self) -> Result<Vec<ResourceLeaseStatus>, StorageError> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn wait_never_retries_once_the_budget_has_elapsed() {
        let locks = SlowConflictLocks::default();
        let manager = ResourceArbiter::new(locks, ResourceLockPolicy::default());
        // The 30 ms attempt outlasts the 10 ms budget, so the retry must not start.
        let result = manager
            .acquire_with_wait(
                TaskId::new("task"),
                AttemptId::new("attempt"),
                vec!["locked".to_string()],
                0,
                10,
                CancellationToken::new(),
            )
            .await;
        assert!(matches!(
            result,
            Err(LockError::Timeout {
                count: 1,
                millis: 10
            })
        ));
        assert_eq!(
            manager
                .repository
                .attempts
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a retry that would start after the deadline must not be attempted"
        );
    }

    #[tokio::test]
    async fn wait_returns_when_cancelled_without_retaining_partial_locks() {
        let manager = ResourceArbiter::new(MemoryLocks::default(), ResourceLockPolicy::default());
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let result = manager
            .acquire_with_wait(
                TaskId::new("task"),
                AttemptId::new("attempt"),
                vec!["locked".to_string()],
                0,
                60_000,
                cancellation,
            )
            .await;
        assert!(matches!(result, Err(LockError::Cancelled { .. })));
    }

    #[tokio::test]
    async fn wait_times_out_on_the_real_clock_while_the_resource_stays_held() {
        let manager = ResourceArbiter::new(
            MemoryLocks::default(),
            ResourceLockPolicy {
                ttl_millis: 120_000,
                renewal_interval_millis: 10,
            },
        );
        manager
            .acquire(
                TaskId::new("holder"),
                AttemptId::new("attempt"),
                vec!["locked".to_string()],
                0,
            )
            .await
            .expect("holder acquires");
        let started = std::time::Instant::now();
        let result = manager
            .acquire_with_wait(
                TaskId::new("task"),
                AttemptId::new("attempt"),
                vec!["locked".to_string()],
                0,
                50,
                CancellationToken::new(),
            )
            .await;
        assert!(
            matches!(
                result,
                Err(LockError::Timeout {
                    count: 1,
                    millis: 50
                })
            ),
            "a held resource must time out, got {result:?}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the wait budget must be honoured on the real clock"
        );
        assert!(
            manager
                .acquire(
                    TaskId::new("holder"),
                    AttemptId::new("attempt"),
                    vec!["locked".to_string()],
                    0,
                )
                .await
                .is_ok(),
            "the holder keeps its lock"
        );
    }

    #[tokio::test]
    async fn rejects_invalid_policy() {
        let manager = ResourceArbiter::new(
            MemoryLocks::default(),
            ResourceLockPolicy {
                ttl_millis: 10,
                renewal_interval_millis: 20,
            },
        );
        assert!(
            manager
                .acquire(
                    TaskId::new("task"),
                    AttemptId::new("attempt"),
                    Vec::new(),
                    0,
                )
                .await
                .is_err()
        );
    }

    #[allow(dead_code)]
    fn unused(error: StorageError) -> StorageError {
        error
    }
}

// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Read paths for the persistent service. The public ordered task list stays unchanged.

use super::{SqliteTaskLedger, map_row, task_record};
use crate::contracts::errors::StorageError;
use crate::contracts::models::TaskStatus;
use crate::contracts::monitoring::TaskStatusSummary;
use crate::contracts::ports::{
    TaskRecord, TaskTransition, TaskTransitionOutcome, WatchdogRepository,
};

impl SqliteTaskLedger {
    /// Check the tasks table and decode its first row in primary key order.
    /// An empty table is ready. Other tables and indexes are outside this probe.
    /// Startup and snapshot reads validate the whole task history.
    pub(crate) async fn probe(&self) -> Result<(), StorageError> {
        sqlx::query_as::<_, (String, String, i64, i64)>(
            "SELECT id, status, created_at, updated_at FROM tasks ORDER BY id LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_row)?
        .map(task_record)
        .transpose()?;
        Ok(())
    }

    /// Any invalid row or unknown status invalidates the entire summary. The extra
    /// group bounds the result without trying to enumerate every corrupt status.
    /// Decode each candidate with the same status parser and checked timestamps as list().
    pub(crate) async fn task_summary(
        &self,
        error_statuses: &[TaskStatus],
    ) -> Result<TaskStatusSummary, StorageError> {
        let groups = sqlx::query_as::<_, (String, String, i64, i64, i64, bool, Option<String>)>(
            include_str!("task_summary.sql"),
        )
        .bind(TaskStatus::ALL.len() as i64 + 1)
        .fetch_all(&self.pool)
        .await
        .map_err(map_row)?;
        let mut summary = TaskStatusSummary::empty();
        let invalid = || StorageError::Corrupt {
            reason: "invalid task in monitoring summary".to_string(),
        };
        // A valid store can omit any status, but can never fill the extra group.
        if groups.len() > TaskStatus::ALL.len() {
            return Err(invalid());
        }
        let mut recent: Option<TaskRecord> = None;
        for (id, status, created_at, updated_at, count, valid, current_id) in groups {
            if !valid {
                return Err(invalid());
            }
            let candidate = task_record((id, status, created_at, updated_at))?;
            let entry = summary
                .counts
                .iter_mut()
                .find(|entry| entry.status == candidate.status)
                .ok_or_else(invalid)?;
            entry.count = u64::try_from(count).map_err(|_| invalid())?;
            if candidate.status == TaskStatus::Running {
                summary.current_task_id =
                    TaskStatusSummary::visible_id(&current_id.ok_or_else(invalid)?);
            }
            if error_statuses.contains(&candidate.status)
                && recent
                    .as_ref()
                    .is_none_or(|prior| recent_order(&candidate) < recent_order(prior))
            {
                recent = Some(candidate);
            }
        }
        if let Some(task) = recent {
            summary.recent_failed_at_millis = Some(task.updated_at_millis);
            summary.recent_failed_task_id = TaskStatusSummary::visible_id(task.task_id.as_str());
        }
        Ok(summary)
    }
}

#[async_trait::async_trait]
impl WatchdogRepository for SqliteTaskLedger {
    /// Release the read connection before the watchdog starts any write transaction.
    async fn stale_page(
        &self,
        cutoff: u64,
        after: Option<&TaskRecord>,
        limit: usize,
    ) -> Result<Vec<TaskRecord>, StorageError> {
        let rows = sqlx::query_as::<_, (String, String, i64, i64)>(include_str!("stale_page.sql"))
            .bind(after.map_or(i64::MIN, |task| task.updated_at_millis as i64))
            .bind(after.map_or(i64::MIN, |task| task.created_at_millis as i64))
            .bind(after.map_or("", |task| task.task_id.as_str()))
            .bind(i64::try_from(cutoff).unwrap_or(i64::MAX))
            .bind(limit as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(map_row)?;
        rows.into_iter().map(task_record).collect()
    }

    async fn try_timeout(
        &self,
        transition: TaskTransition,
        observed_updated_at: u64,
        cutoff: u64,
    ) -> Result<TaskTransitionOutcome, StorageError> {
        if transition.from != TaskStatus::Running || transition.to != TaskStatus::Failed {
            return Err(StorageError::PreconditionFailed {
                reason: "a timeout must transition from Running to Failed".into(),
            });
        }
        if observed_updated_at > cutoff {
            return Ok(TaskTransitionOutcome::Stale);
        }
        self.transition(
            transition,
            super::TransitionContext::Timeout(observed_updated_at),
        )
        .await
    }
}

// The list path retains the first task among tied latest updates, including
// ties across different statuses selected by a custom monitoring predicate.
fn recent_order(task: &TaskRecord) -> (std::cmp::Reverse<u64>, u64, &str) {
    (
        std::cmp::Reverse(task.updated_at_millis),
        task.created_at_millis,
        task.task_id.as_str(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::storage::sqlite::{migration_delta_after_second_run, open};
    use crate::contracts::ports::TaskRepository;

    async fn fixture() -> (tempfile::TempDir, SqliteTaskLedger) {
        let dir = tempfile::tempdir().unwrap();
        let pool = open(&dir.path().join("octog.db")).await.unwrap();
        assert_eq!(migration_delta_after_second_run(&pool).await.unwrap(), 0);
        (dir, SqliteTaskLedger::new(pool))
    }

    #[tokio::test]
    async fn task_summary_uses_covering_indexes_without_sorting_history() {
        let (_dir, ledger) = fixture().await;
        // Pin both plans on bundled SQLite. The time index orders updates before
        // creation, so it cannot also supply the current task in creation order.
        assert_eq!(
            TaskStatus::Running.as_str(),
            "running",
            "migration 0022 predicate"
        );
        let plan = sqlx::query_as::<_, (i64, i64, i64, String)>(concat!(
            "EXPLAIN QUERY PLAN ",
            include_str!("task_summary.sql")
        ))
        .bind(TaskStatus::ALL.len() as i64 + 1)
        .fetch_all(&ledger.pool)
        .await
        .unwrap();
        for index in ["idx_tasks_status_time", "idx_tasks_running_creation"] {
            assert!(plan.iter().any(|row| row.3.contains(index)), "{plan:?}");
        }
        assert!(
            plan.iter().all(|row| !row.3.contains("TEMP B-TREE")),
            "{plan:?}"
        );
    }

    #[tokio::test]
    async fn range_query_is_indexed_inclusive_and_bounded() {
        let (_dir, ledger) = fixture().await;
        let plan = sqlx::query_as::<_, (i64, i64, i64, String)>(concat!(
            "EXPLAIN QUERY PLAN ",
            include_str!("stale_page.sql")
        ))
        .bind(0_i64)
        .bind(0_i64)
        .bind("")
        .bind(42_i64)
        .bind(1_i64)
        .fetch_all(&ledger.pool)
        .await
        .unwrap();
        assert!(
            plan.iter().any(|row| row.3.contains("SEARCH tasks")
                && row.3.contains("idx_tasks_status_time")
                && row.3.contains("updated_at")),
            "{plan:?}"
        );
        assert!(
            plan.iter().all(|row| !row.3.contains("TEMP B-TREE")),
            "{plan:?}"
        );
        sqlx::query(
            "INSERT INTO tasks(id, status, created_at, updated_at) VALUES
            ('a','running',1,42), ('b','running',1,42), ('c','running',1,43), ('d','queued',1,1)",
        )
        .execute(&ledger.pool)
        .await
        .unwrap();
        let first = ledger.stale_page(42, None, 1).await.unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].task_id.as_str(), "a");
        let next = ledger.stale_page(42, first.last(), 2).await.unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].task_id.as_str(), "b");
        assert!(ledger.stale_page(41, None, 1).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn list_and_summary_reject_bad_statuses_and_negative_times_in_mixed_groups() {
        let (_dir, ledger) = fixture().await;
        sqlx::query(
            "INSERT INTO tasks(id, status, created_at, updated_at) VALUES
             ('a','failed',1,50),('b','failed',2,1)",
        )
        .execute(&ledger.pool)
        .await
        .unwrap();
        for sql in [
            "UPDATE tasks SET status='invalid' WHERE id='b'",
            "UPDATE tasks SET status='Failed' WHERE id='b'",
            "UPDATE tasks SET status='failed', created_at=-1 WHERE id='b'",
            "UPDATE tasks SET created_at=1, updated_at=-1 WHERE id='b'",
        ] {
            sqlx::query(sql).execute(&ledger.pool).await.unwrap();
            assert!(matches!(
                ledger.list().await,
                Err(StorageError::Corrupt { .. })
            ));
            assert!(matches!(
                ledger.task_summary(&[TaskStatus::Failed]).await,
                Err(StorageError::Corrupt { .. })
            ));
        }
    }

    #[tokio::test]
    async fn legacy_ids_count_without_leaking_a_truncated_identity() {
        let (_dir, ledger) = fixture().await;
        let prefix = "a".repeat(255);
        for (id, status) in [
            (format!("{prefix}-b"), "failed"),
            (format!("{prefix}-c"), "running"),
        ] {
            sqlx::query("INSERT INTO tasks(id,status,created_at,updated_at) VALUES (?,?,1,50)")
                .bind(id)
                .bind(status)
                .execute(&ledger.pool)
                .await
                .unwrap();
        }
        let summary = ledger.task_summary(&[TaskStatus::Failed]).await.unwrap();
        assert_eq!(
            summary.counts.iter().map(|entry| entry.count).sum::<u64>(),
            2
        );
        assert_eq!(summary.current_task_id, None);
        assert_eq!(summary.recent_failed_task_id, None);
        assert_eq!(summary.recent_failed_at_millis, Some(50));
        // A reportable prefix precedes its longer counterpart in a cross-group tie.
        sqlx::query("INSERT INTO tasks(id,status,created_at,updated_at) VALUES (?,'queued',1,50)")
            .bind(&prefix)
            .execute(&ledger.pool)
            .await
            .unwrap();
        let summary = ledger
            .task_summary(&[TaskStatus::Failed, TaskStatus::Queued])
            .await
            .unwrap();
        assert_eq!(
            summary.recent_failed_task_id.as_deref(),
            Some(prefix.as_str())
        );
    }

    #[tokio::test]
    async fn an_unknown_group_is_detected_even_when_all_known_groups_exist() {
        let (_dir, ledger) = fixture().await;
        for status in TaskStatus::ALL {
            sqlx::query("INSERT INTO tasks (id,status,updated_at) VALUES (?1,?1,0)")
                .bind(status.as_str())
                .execute(&ledger.pool)
                .await
                .unwrap();
        }
        assert!(ledger.task_summary(&[]).await.is_ok());
        sqlx::query("INSERT INTO tasks (id,status,updated_at) VALUES ('extra','zzz',0)")
            .execute(&ledger.pool)
            .await
            .unwrap();
        assert!(matches!(
            ledger.task_summary(&[]).await,
            Err(StorageError::Corrupt { .. })
        ));
        // More invalid groups than the entire result bound, sorting before valid ones.
        for n in 0..=TaskStatus::ALL.len() {
            sqlx::query("INSERT INTO tasks (id,status,updated_at) VALUES (?1,?1,0)")
                .bind(format!("bad-{n}"))
                .execute(&ledger.pool)
                .await
                .unwrap();
        }
        assert!(matches!(
            ledger.task_summary(&[]).await,
            Err(StorageError::Corrupt { .. })
        ));
    }

    #[tokio::test]
    async fn list_and_summary_reject_malformed_ids_even_outside_the_selected_row() {
        let (_dir, ledger) = fixture().await;
        sqlx::query(
            "INSERT INTO tasks(id,status,created_at,updated_at) VALUES ('ok','failed',2,2)",
        )
        .execute(&ledger.pool)
        .await
        .unwrap();
        // The latest failure is valid. Group validation must still see the older row.
        for id in ["", "a\0b", "a\nb", "a\u{7f}", "caf\u{e9}"] {
            sqlx::query(
                "INSERT INTO tasks(id,status,created_at,updated_at) VALUES (?,'failed',1,1)",
            )
            .bind(id)
            .execute(&ledger.pool)
            .await
            .unwrap();
            let summary = ledger.task_summary(&[TaskStatus::Failed]).await;
            assert!(
                matches!(summary, Err(StorageError::Corrupt { .. })),
                "{id:?}"
            );
            assert!(
                matches!(ledger.list().await, Err(StorageError::Corrupt { .. })),
                "{id:?}"
            );
            sqlx::query("DELETE FROM tasks WHERE created_at=1")
                .execute(&ledger.pool)
                .await
                .unwrap();
        }
        sqlx::query(
            "INSERT INTO tasks(id,status,created_at,updated_at)
             VALUES (CAST(X'80' AS TEXT),'failed',1,1)",
        )
        .execute(&ledger.pool)
        .await
        .unwrap();
        assert!(ledger.list().await.is_err());
        assert!(ledger.task_summary(&[TaskStatus::Failed]).await.is_err());
    }

    #[tokio::test]
    async fn legacy_printable_ids_remain_readable_without_applying_create_rules() {
        let (_dir, ledger) = fixture().await;
        sqlx::query("INSERT INTO tasks(id,status,updated_at) VALUES ('legacy__child','running',0)")
            .execute(&ledger.pool)
            .await
            .unwrap();
        let rows = ledger.list().await.unwrap();
        assert_eq!(rows[0].task_id.as_str(), "legacy__child");
        let summary = ledger.task_summary(&[]).await.unwrap();
        assert_eq!(
            summary.current_task_id.as_deref(),
            Some(rows[0].task_id.as_str())
        );
    }

    #[tokio::test]
    async fn stored_zero_and_max_timestamps_and_predicate_ties_match_list_order() {
        let (_dir, ledger) = fixture().await;
        sqlx::query(
            "INSERT INTO tasks(id,status,created_at,updated_at) VALUES
             ('legacy','created',0,0), ('z','queued',1,9223372036854775807),
             ('b','failed',1,9223372036854775807), ('a','queued',2,9223372036854775807)",
        )
        .execute(&ledger.pool)
        .await
        .unwrap();
        let rows = ledger.list().await.unwrap();
        assert_eq!(rows[0].updated_at_millis, 0);
        let selected = [TaskStatus::Queued, TaskStatus::Failed];
        let summary = ledger.task_summary(&selected).await.unwrap();
        assert_eq!(
            summary.recent_failed_task_id.as_deref(),
            Some(rows[1].task_id.as_str())
        );
        assert_eq!(summary.recent_failed_at_millis, Some(i64::MAX as u64));
        let queued = ledger.task_summary(&[TaskStatus::Queued]).await.unwrap();
        assert_eq!(queued.recent_failed_task_id.as_deref(), Some("z"));
        let none = ledger.task_summary(&[]).await.unwrap();
        assert_eq!(none.counts, summary.counts);
        assert_eq!(
            (none.recent_failed_task_id, none.recent_failed_at_millis),
            (None, None)
        );
    }

    #[tokio::test]
    async fn timeout_guards_are_distinct_from_stale_observations() {
        use crate::contracts::models::TaskId;
        use crate::contracts::ports::CommittedTaskTransition;
        let (_dir, ledger) = fixture().await;
        let pool = &ledger.pool;
        sqlx::raw_sql(
            "INSERT INTO tasks(id,status,created_at,updated_at) VALUES
         ('t000','running',1,1), ('t001','running',1,1), ('t002','running',1,1);
         INSERT INTO sessions(id,created_at) VALUES ('s',1);
         INSERT INTO attempts(id,task_id,session_id,reason,started_at)
         VALUES ('t000','t000','s','initial',1), ('t001','t001','s','initial',1);
         INSERT INTO operations(id,task_id,attempt_id,status,args_hash,tool_name,created_at)
         VALUES ('t000','t000','t000','Executing','args','tool',1),
                ('t001','t001','t001','Unknown','args','tool',1);",
        )
        .execute(pool)
        .await
        .unwrap();
        let transition = |id: &str| TaskTransition {
            task_id: TaskId::new(id),
            from: TaskStatus::Running,
            to: TaskStatus::Failed,
            event_kind: "task.timeout".into(),
            event_payload: "{}".into(),
            outbox_event_id: format!("task-timeout-{id}"),
            outbox_topic: "task.lifecycle".into(),
            timestamp_millis: 3,
        };
        use TaskTransitionOutcome::{
            BlockedByExecuting, BlockedByUnreviewedUnknown, Committed, Stale,
        };
        for (id, observed, cutoff, expected) in [
            ("missing", 1, 2, Stale),
            ("t000", 2, 2, Stale),
            ("t000", 1, 0, Stale),
            ("t000", 1, 1, BlockedByExecuting),
            ("t001", 1, 1, BlockedByUnreviewedUnknown),
        ] {
            assert_eq!(
                ledger
                    .try_timeout(transition(id), observed, cutoff)
                    .await
                    .unwrap(),
                expected,
                "task {id}, observation {observed}, cutoff {cutoff}"
            );
        }
        let mut invalid = transition("t002");
        invalid.to = TaskStatus::Completed;
        assert!(matches!(
            ledger.try_timeout(invalid, 1, 2).await,
            Err(StorageError::PreconditionFailed { .. })
        ));
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM task_events")
                .fetch_one(pool)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM outbox")
                .fetch_one(pool)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            ledger.try_timeout(transition("t002"), 1, 1).await.unwrap(),
            Committed(CommittedTaskTransition { event_seq: 1 })
        );
        assert_eq!(
            ledger.try_timeout(transition("t002"), 3, 3).await.unwrap(),
            Stale
        );
    }
}

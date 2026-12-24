// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! D-05: the configured agent controls the deadline of a child approval.

use std::path::Path;

use octog::adapters::storage::sqlite::approvals::SqliteApprovalRepository;
use octog::adapters::storage::sqlite::open;
use octog::bootstrap::{Composition, Config, build_persistent};
use octog::contracts::errors::ApprovalError;
use octog::contracts::models::{ApprovalId, AttemptId, TaskId, TaskStatus};
use octog::contracts::ports::{ApprovalRepository, TaskRepository};
use octog::runtime::approval_control::{ApprovalOutcome, ApprovalRequest};
use tokio_util::sync::CancellationToken;

fn configure(root: &Path, seconds: Option<u64>) -> Config {
    let yaml = "spec_version: 1
name: root
description: test
spawn: true
executor:
  type: acp
  config:
    harness: test
prompt: test
async: true
cancellable: true
timers: false
os_env:
  cwd: .
";
    let guardrails = seconds
        .map(|s| format!("guardrails:\n  ask_timeout: {s}\n"))
        .unwrap_or_default();
    std::fs::write(root.join("config.yaml"), format!("{yaml}{guardrails}")).unwrap();
    agent_config(root, root)
}

fn agent_config(root: &Path, agent_dir: &Path) -> Config {
    Config::new(root.join("data"))
        .with_signal_sources_yaml(&format!(
            "agent_defaults:\n  agent_dir: '{}'\n",
            agent_dir.display().to_string().replace('\'', "''")
        ))
        .unwrap()
}

async fn request(config: &Config, now: u64) -> (Composition, SqliteApprovalRepository) {
    let (app, _) = build_persistent(config).await.unwrap();
    let pool = open(&config.database_path()).await.unwrap();
    // Seed a running child and its owning attempt. All approval writes go through the
    // production gate, including the choice of whether the wait has a deadline.
    sqlx::raw_sql(
        "INSERT INTO tasks (id, status, updated_at, created_at)
             VALUES ('parent', 'waiting_children', 0, 0), ('child', 'running', 0, 0);
         INSERT INTO sessions (id, created_at) VALUES ('p', 0), ('c', 0);
         INSERT INTO attempts (id, task_id, session_id, reason, started_at)
             VALUES ('pa', 'parent', 'p', 'test', 0), ('ca', 'child', 'c', 'test', 0);
         INSERT INTO subtasks (task_id, parent_task_id, parent_attempt_id, root_task_id,
                               title, agent, purpose, snapshot_hash, created_at_millis)
             VALUES ('child', 'parent', 'pa', 'parent', 'work', 'worker', 'implement', 'snap', 0);",
    )
    .execute(&pool)
    .await
    .unwrap();
    app.approval_control()
        .expect("persistent composition must provide the approval gate without evolution")
        .request(ApprovalRequest {
            approval_id: ApprovalId::new("ask"),
            task_id: TaskId::new("child"),
            attempt_id: AttemptId::new("ca"),
            worktree_head: "head".into(),
            snapshot_hash: "snap".into(),
            now_millis: now,
            revoked_tokens: Vec::new(),
        })
        .await
        .unwrap();
    assert_eq!(child_status(&app).await, TaskStatus::WaitingApproval);
    (app, SqliteApprovalRepository::new(pool))
}

async fn child_status(app: &Composition) -> TaskStatus {
    app.task_ledger()
        .unwrap()
        .get(&TaskId::new("child"))
        .await
        .unwrap()
        .status
}

#[tokio::test]
async fn configured_wait_keeps_its_original_deadline_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    // Keep the initial deadline ahead of startup reconciliation's real clock. Drive
    // the two boundary checks with explicit timestamps, without sleeping.
    let start = 4_102_444_800_000;
    let (app, approvals) = request(&configure(dir.path(), Some(2)), start).await;
    let id = ApprovalId::new("ask");
    let deadline = start + 2_000;
    assert_eq!(
        approvals.get(&id).await.unwrap().deadline_at_millis,
        Some(deadline)
    );
    drop(app);

    let (restarted, _) = build_persistent(&configure(dir.path(), None))
        .await
        .unwrap();
    let gate = restarted.approval_control().unwrap();
    assert!(gate.expire_overdue(deadline - 1).await.unwrap().is_empty());
    assert_eq!(child_status(&restarted).await, TaskStatus::WaitingApproval);
    let expired = gate.expire_overdue(deadline).await.unwrap();
    assert_eq!(approvals.get(&id).await.unwrap().status, "expired");
    assert_eq!(expired, [id]);
    assert_eq!(child_status(&restarted).await, TaskStatus::NeedsHumanCheck);
    assert!(gate.expire_overdue(deadline + 1).await.unwrap().is_empty());
    let events = restarted
        .task_ledger()
        .unwrap()
        .events(&TaskId::new("child"))
        .await
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind == "approval_expired")
            .count(),
        1
    );
}

#[tokio::test]
async fn overdue_during_downtime_requires_human_check_on_startup() {
    let dir = tempfile::tempdir().unwrap();
    let config = configure(dir.path(), Some(1));
    drop(request(&config, 1_000).await);
    let (restarted, _) = build_persistent(&config).await.unwrap();
    assert_eq!(child_status(&restarted).await, TaskStatus::NeedsHumanCheck);
}

#[tokio::test]
async fn service_scan_expires_only_configured_waits() {
    for (timeout, expected) in [
        (Some(1), TaskStatus::NeedsHumanCheck),
        (None, TaskStatus::WaitingApproval),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (app, approvals) = request(&configure(dir.path(), timeout), 1_000).await;
        let record = approvals.get(&ApprovalId::new("ask")).await.unwrap();
        assert_eq!(record.deadline_at_millis, timeout.map(|_| 2_000));
        app.watchdog().unwrap().scan().await.unwrap();
        assert_eq!(child_status(&app).await, expected);
    }
}

#[tokio::test]
async fn approval_at_the_deadline_cannot_release_a_child_between_scans() {
    let dir = tempfile::tempdir().unwrap();
    let (app, _) = request(&configure(dir.path(), Some(1)), 1_000).await;
    let result = app
        .approval_control()
        .unwrap()
        .decide(
            &TaskId::new("child"),
            &ApprovalId::new("ask"),
            true,
            2_000,
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(result, Err(ApprovalError::Expired { .. })));
    assert_eq!(child_status(&app).await, TaskStatus::NeedsHumanCheck);
}

#[tokio::test]
async fn a_timely_decision_is_still_idempotent_after_the_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let (app, _) = request(&configure(dir.path(), Some(1)), 1_000).await;
    for now in [1_999, 2_000] {
        let outcome = app
            .approval_control()
            .unwrap()
            .decide(
                &TaskId::new("child"),
                &ApprovalId::new("ask"),
                true,
                now,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(outcome, ApprovalOutcome::Granted);
        assert_eq!(child_status(&app).await, TaskStatus::Queued);
    }
}

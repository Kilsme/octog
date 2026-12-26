// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! D-05: the configured agent controls the deadline of a child approval.

use std::path::Path;
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use octog::adapters::http::TaskWatchdogEvent;
use octog::adapters::storage::sqlite::approvals::SqliteApprovalRepository;
use octog::adapters::storage::sqlite::open;
use octog::bootstrap::{Composition, Config, build_persistent};
use octog::contracts::errors::{ApprovalError, StorageError};
use octog::contracts::models::{ApprovalId, AttemptId, TaskId, TaskStatus};
use octog::contracts::ports::{ApprovalRepository, TaskRepository};
use octog::runtime::approval_control::{ApprovalOutcome, ApprovalRequest};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use crate::boundary_support::Capture;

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
             VALUES ('child', 'parent', 'pa', 'parent', 'work', 'worker', 'implement', 'snap', 0);
         INSERT INTO parent_waits (parent_task_id, parent_attempt_id, deadline_millis, created_at_millis)
             VALUES ('parent', 'pa', 123456, 0);",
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
async fn polly_persists_a_one_day_approval_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let polly = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/polly");
    let start = 1_000;
    let (_app, approvals) = request(&agent_config(dir.path(), &polly), start).await;
    let record = approvals.get(&ApprovalId::new("ask")).await.unwrap();
    assert_eq!(record.deadline_at_millis, Some(start + 86_400_000));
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
    let child = TaskId::new("child");
    let count = restarted
        .task_ledger()
        .unwrap()
        .events(&child)
        .await
        .unwrap()
        .len();
    drop(restarted);
    let (again, _) = build_persistent(&config).await.unwrap();
    assert_eq!(child_status(&again).await, TaskStatus::NeedsHumanCheck);
    assert_eq!(
        again
            .task_ledger()
            .unwrap()
            .events(&child)
            .await
            .unwrap()
            .len(),
        count
    );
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
        assert!(app.watchdog().unwrap().scan().await.unwrap().is_empty());
        assert_eq!(child_status(&app).await, expected);
    }
}

async fn assert_scan_evidence(pool: &sqlx::SqlitePool, timed_out: i64, expired: i64) {
    let counts: (i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT
           (SELECT count(*) FROM task_events WHERE task_id = 'other' AND kind = 'task.timeout'),
           (SELECT count(*) FROM outbox WHERE event_id = 'task-timeout-other' AND topic = 'task.lifecycle'),
           (SELECT count(*) FROM task_events WHERE task_id = 'child' AND kind = 'approval_expired'),
           (SELECT count(*) FROM outbox WHERE event_id = 'approval-expired-ask' AND topic = 'task.approval'),
           (SELECT deadline_millis FROM parent_waits WHERE parent_task_id = 'parent')",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(counts, (timed_out, timed_out, expired, expired, 123456));
}

#[tokio::test]
async fn running_task_write_failure_does_not_prevent_approval_expiry() {
    let dir = tempfile::tempdir().unwrap();
    let config = configure(dir.path(), Some(1));
    let (app, approvals) = request(&config, 1_000).await;
    let pool = open(&config.database_path()).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO tasks (id, status, created_at, updated_at) VALUES ('other', 'running', 0, 0);
         CREATE TRIGGER fail_timeout BEFORE INSERT ON outbox WHEN NEW.event_id = 'task-timeout-other'
         BEGIN SELECT RAISE(ABORT, 'injected timeout failure'); END;",
    )
    .execute(&pool)
    .await
    .unwrap();
    app.watchdog()
        .unwrap()
        .scan()
        .await
        .expect_err("timeout write failed");
    assert_eq!(child_status(&app).await, TaskStatus::NeedsHumanCheck);
    assert_eq!(
        approvals.get(&ApprovalId::new("ask")).await.unwrap().status,
        "expired"
    );
    assert_scan_evidence(&pool, 0, 1).await;
}

#[tokio::test]
async fn approval_outbox_failure_does_not_starve_running_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let config = configure(dir.path(), Some(1));
    let (mut app, approvals) = request(&config, 1_000).await;
    let pool = open(&config.database_path()).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO tasks (id, status, created_at, updated_at) VALUES ('other', 'running', 0, 0);
         CREATE TRIGGER fail_expiry BEFORE INSERT ON outbox WHEN NEW.event_id = 'approval-expired-ask'
         BEGIN SELECT RAISE(ABORT, 'injected expiry failure'); END;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut events = app
        .service()
        .unwrap()
        .router()
        .oneshot(
            Request::get("/api/watchdog/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
        .into_body();
    let watchdog = app.watchdog().unwrap();
    let ask = ApprovalId::new("ask");
    // The background loop relies on the shared scan's warning to diagnose failures.
    let capture = Capture::install();
    let error = watchdog.scan().await.expect_err("expiry write failed");
    let records = capture.records();
    drop(capture);
    let StorageError::Unavailable { reason } = error else {
        panic!("expected the injected expiry write failure");
    };
    assert!(reason.contains("injected expiry failure"));
    let warning = records
        .iter()
        .find(|event| {
            event.level == "WARN"
                && event.values("message") == ["watchdog approval expiry scan failed"]
        })
        .expect("approval expiry warning");
    assert_eq!(warning.values("error"), [reason.as_str()]);
    assert_eq!(child_status(&app).await, TaskStatus::WaitingApproval);
    assert_eq!(approvals.get(&ask).await.unwrap().status, "requested");
    let other = app
        .task_ledger()
        .unwrap()
        .get(&TaskId::new("other"))
        .await
        .unwrap();
    assert_eq!(other.status, TaskStatus::Failed);
    assert_scan_evidence(&pool, 1, 0).await;

    sqlx::query("DROP TRIGGER fail_expiry")
        .execute(&pool)
        .await
        .unwrap();
    assert!(watchdog.scan().await.unwrap().is_empty());
    assert!(watchdog.scan().await.unwrap().is_empty());
    assert_eq!(child_status(&app).await, TaskStatus::NeedsHumanCheck);
    assert_eq!(approvals.get(&ask).await.unwrap().status, "expired");
    assert_scan_evidence(&pool, 1, 1).await;

    // An ordered marker lets us check for extra notifications without sleeping.
    app.watchdog_feed()
        .unwrap()
        .publish(TaskWatchdogEvent::timeout("end"));
    let mut bytes = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !bytes.ends_with(b"data: end\n\n") {
            let frame = events.frame().await.unwrap().unwrap();
            bytes.extend_from_slice(&frame.into_data().unwrap());
        }
    })
    .await
    .expect("watchdog stream reached the marker");
    let stream = std::str::from_utf8(&bytes).unwrap();
    let ids: Vec<_> = stream
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .collect();
    assert_eq!(ids, ["other", "end"]);
}

#[tokio::test]
async fn approval_at_or_after_the_deadline_cannot_release_a_child_between_scans() {
    for now in [2_000, 2_001] {
        let dir = tempfile::tempdir().unwrap();
        let (app, _) = request(&configure(dir.path(), Some(1)), 1_000).await;
        let result = app
            .approval_control()
            .unwrap()
            .decide(
                &TaskId::new("child"),
                &ApprovalId::new("ask"),
                true,
                now,
                CancellationToken::new(),
            )
            .await;
        assert!(matches!(result, Err(ApprovalError::Expired { .. })));
        assert_eq!(child_status(&app).await, TaskStatus::NeedsHumanCheck);
    }
}

#[tokio::test]
async fn a_timely_decision_is_still_idempotent_after_the_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let (app, _) = request(&configure(dir.path(), Some(1)), 1_000).await;
    for now in [1_999, 2_000, 2_001] {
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

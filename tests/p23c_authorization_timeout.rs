// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! P23-C standing authorization and approval timeout (Issue #11 C-06, C-10, C-11, C-19, C-23).
//!
//! Storage-level rows run against real SQLite; the purpose-binding rows drive the real
//! `sys_*` tools through the production composition root.

use std::sync::Arc;

use octog::adapters::storage::sqlite::ledger::{SqliteStartupReconciliation, SqliteTaskLedger};
use octog::adapters::storage::sqlite::open;
use octog::adapters::storage::sqlite::orchestration::SqliteStandingAuthorizationStore;
use octog::adapters::storage::sqlite::{Pool, migration_delta_after_second_run};
use octog::contracts::orchestration::{
    AuthorizationOutcome, AuthorizationRefusal, Purpose, StandingAuthorization,
    StandingAuthorizationStore,
};
use octog::contracts::ports::ApprovalRepository;

async fn pool() -> (Pool, tempfile::TempDir) {
    let temp = tempfile::TempDir::new().expect("temp dir");
    let pool = open(&temp.path().join("octog.db")).await.expect("pool");
    migration_delta_after_second_run(&pool)
        .await
        .expect("migrate");
    (pool, temp)
}

fn bundle(purpose: Purpose, tools: &str, expires: u64) -> StandingAuthorization {
    StandingAuthorization {
        task_id: octog::contracts::models::TaskId::new("task"),
        attempt_id: octog::contracts::models::AttemptId::new("att-task"),
        principal: "operator".to_string(),
        harness_id: "acp:claude".to_string(),
        purpose,
        tool_set: tools.to_string(),
        expires_at_millis: expires,
    }
}

async fn seed_task(pool: &Pool, id: &str, status: &str) {
    sqlx::query("INSERT INTO tasks (id, status, updated_at, created_at) VALUES (?, ?, 0, 0)")
        .bind(id)
        .bind(status)
        .execute(pool)
        .await
        .expect("task");
    let session = format!("session-{id}");
    sqlx::query("INSERT INTO sessions (id, created_at) VALUES (?, 0)")
        .bind(&session)
        .execute(pool)
        .await
        .expect("session");
    sqlx::query(
        "INSERT INTO attempts (id, task_id, session_id, reason, started_at)
         VALUES (?, ?, ?, 'test', 0)",
    )
    .bind(format!("att-{id}"))
    .bind(id)
    .bind(&session)
    .execute(pool)
    .await
    .expect("attempt");
}

async fn task_status(pool: &Pool, id: &str) -> String {
    sqlx::query_scalar("SELECT status FROM tasks WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// C-11: a bundle may narrow the tool set, purpose and TTL, never widen any of them.
#[tokio::test]
async fn c11_bundles_only_tighten() {
    let (pool, _t) = pool().await;
    seed_task(&pool, "task", "running").await;
    let store = SqliteStandingAuthorizationStore::new(pool.clone());
    let full = r#"["sys_session_send","sys_session_create"]"#;
    assert_eq!(
        store
            .bind(bundle(Purpose::Implement, full, 10_000))
            .await
            .unwrap(),
        AuthorizationOutcome::Created
    );

    // Narrowing is accepted.
    let narrowed = StandingAuthorization {
        tool_set: r#"["sys_session_send"]"#.to_string(),
        purpose: Purpose::Review,
        expires_at_millis: 5_000,
        ..bundle(Purpose::Implement, full, 10_000)
    };
    assert_eq!(
        store.bind(narrowed).await.unwrap(),
        AuthorizationOutcome::Bound,
        "a narrower tool set, a read-only purpose and a shorter TTL tighten"
    );

    // Each widening dimension is refused on its own.
    let wider_tools = StandingAuthorization {
        tool_set: full.to_string(),
        ..bundle(Purpose::Review, full, 5_000)
    };
    assert_eq!(
        store.bind(wider_tools).await.unwrap_err(),
        AuthorizationRefusal::Widens { field: "tool_set" }
    );
    let wider_purpose = bundle(Purpose::Implement, r#"["sys_session_send"]"#, 5_000);
    assert_eq!(
        store.bind(wider_purpose).await.unwrap_err(),
        AuthorizationRefusal::Widens { field: "purpose" },
        "a read-only grant can never be widened back to implement"
    );
    let longer_ttl = StandingAuthorization {
        expires_at_millis: 6_000,
        ..bundle(Purpose::Review, r#"["sys_session_send"]"#, 6_000)
    };
    assert_eq!(
        store.bind(longer_ttl).await.unwrap_err(),
        AuthorizationRefusal::Widens { field: "ttl" }
    );
}

/// C-11 / C-19: a read-only grant denies every write-class tool; a revoked or expired grant
/// denies everything at the next checkpoint.
#[tokio::test]
async fn c11_read_only_and_revoked_grants_deny() {
    let (pool, _t) = pool().await;
    seed_task(&pool, "task", "running").await;
    let store = SqliteStandingAuthorizationStore::new(pool.clone());
    store
        .bind(bundle(
            Purpose::Review,
            r#"["sys_read_inbox","sys_os_shell"]"#,
            10_000,
        ))
        .await
        .unwrap();
    let task = octog::contracts::models::TaskId::new("task");
    let att = octog::contracts::models::AttemptId::new("att-task");
    assert_eq!(
        store
            .decide(&task, &att, Purpose::Review, "sys_os_shell", true, 1)
            .await
            .unwrap(),
        octog::contracts::orchestration::AuthorizationDecision::Denied {
            reason: "read-only purpose denies write-class tools"
        }
    );
    assert_eq!(
        store
            .decide(&task, &att, Purpose::Review, "sys_read_inbox", false, 1)
            .await
            .unwrap(),
        octog::contracts::orchestration::AuthorizationDecision::Allowed
    );
    assert_eq!(
        store
            .decide(&task, &att, Purpose::Implement, "sys_read_inbox", false, 1)
            .await
            .unwrap(),
        octog::contracts::orchestration::AuthorizationDecision::Denied {
            reason: "purpose mismatch"
        },
        "a call that claims implement is denied under a review grant (flat purpose set)"
    );

    // Expiry.
    assert_eq!(
        store
            .decide(
                &task,
                &att,
                Purpose::Review,
                "sys_read_inbox",
                false,
                10_000
            )
            .await
            .unwrap(),
        octog::contracts::orchestration::AuthorizationDecision::Denied {
            reason: "standing authorization expired"
        }
    );

    // Revocation: unconsumed tickets are invalid at the next checkpoint.
    store.revoke(&task, &att, 2).await.unwrap();
    assert_eq!(
        store
            .decide(&task, &att, Purpose::Review, "sys_read_inbox", false, 3)
            .await
            .unwrap(),
        octog::contracts::orchestration::AuthorizationDecision::Denied {
            reason: "no standing authorization"
        }
    );
}

/// C-19: the purpose set is flat; an unknown or "narrower" purpose is invalid, never parsed.
#[test]
fn c19_purpose_set_is_flat() {
    for known in ["implement", "review", "explore", "search"] {
        assert!(Purpose::parse(known).is_some(), "{known} is a purpose");
    }
    for claimed in ["narrower", "implement-readonly", "IMPLEMENT", ""] {
        assert!(
            Purpose::parse(claimed).is_none(),
            "{claimed} is not a purpose"
        );
    }
    assert!(!Purpose::Implement.is_read_only());
    for read_only in [Purpose::Review, Purpose::Explore, Purpose::Search] {
        assert!(read_only.is_read_only());
    }
}

/// C-10: `ask_timeout` is a persisted wall-clock deadline. A wait past its deadline goes to
/// `NeedsHumanCheck`; a wait inside its deadline survives a restart untouched.
#[tokio::test]
async fn c10_ask_timeout_expires_and_a_live_wait_survives_restart() {
    let (pool, _t) = pool().await;
    seed_task(&pool, "expired", "running").await;
    seed_task(&pool, "live", "running").await;
    let approvals =
        octog::adapters::storage::sqlite::approvals::SqliteApprovalRepository::new(pool.clone());
    let now = 1_000_000u64;
    for (task, deadline) in [("expired", Some(now - 1)), ("live", Some(now + 60_000))] {
        approvals
            .enter_waiting(
                octog::contracts::ports::ApprovalRecord {
                    approval_id: octog::contracts::models::ApprovalId::new(format!("ap-{task}")),
                    task_id: octog::contracts::models::TaskId::new(task),
                    attempt_id: octog::contracts::models::AttemptId::new(format!("att-{task}")),
                    status: "requested".to_string(),
                    worktree_head: "head".to_string(),
                    snapshot_hash: "snap".to_string(),
                    created_at_millis: now,
                    deadline_at_millis: deadline,
                },
                Vec::new(),
                now,
            )
            .await
            .expect("enter waiting");
    }
    // The persisted deadline round-trips, so a restart reads the same value.
    let stored = approvals
        .get(&octog::contracts::models::ApprovalId::new("ap-live"))
        .await
        .unwrap();
    assert_eq!(stored.deadline_at_millis, Some(now + 60_000));

    let expired = approvals.expire_overdue(now).await.unwrap();
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].as_str(), "ap-expired");
    assert_eq!(task_status(&pool, "expired").await, "needs_human_check");
    assert_eq!(task_status(&pool, "live").await, "waiting_approval");
    assert_eq!(
        approvals
            .get(&octog::contracts::models::ApprovalId::new("ap-expired"))
            .await
            .unwrap()
            .status,
        "expired"
    );

    // Restart: the live wait is still inside its deadline, so it is neither reset nor cut
    // short; the expired one is already suspended and stays so (idempotent).
    let report = SqliteStartupReconciliation::new(pool.clone())
        .startup_reconciliation_at(now)
        .await
        .unwrap();
    assert_eq!(task_status(&pool, "live").await, "waiting_approval");
    assert_eq!(task_status(&pool, "expired").await, "needs_human_check");
    assert_eq!(
        report.tasks_suspended, 0,
        "no Task changed state on this restart"
    );
    let again = approvals.expire_overdue(now).await.unwrap();
    assert!(again.is_empty(), "expiry is idempotent");
    // Once the deadline passes, the same wait is expired exactly as before the restart.
    let later = approvals.expire_overdue(now + 60_001).await.unwrap();
    assert_eq!(later.len(), 1);
    assert_eq!(task_status(&pool, "live").await, "needs_human_check");
}

/// C-10: a wait without a deadline never expires (the default before `ask_timeout` existed).
#[tokio::test]
async fn c10_wait_without_deadline_never_expires() {
    let (pool, _t) = pool().await;
    seed_task(&pool, "task", "running").await;
    let approvals =
        octog::adapters::storage::sqlite::approvals::SqliteApprovalRepository::new(pool.clone());
    approvals
        .enter_waiting(
            octog::contracts::ports::ApprovalRecord {
                approval_id: octog::contracts::models::ApprovalId::new("ap"),
                task_id: octog::contracts::models::TaskId::new("task"),
                attempt_id: octog::contracts::models::AttemptId::new("att-task"),
                status: "requested".to_string(),
                worktree_head: "head".to_string(),
                snapshot_hash: "snap".to_string(),
                created_at_millis: 1,
                deadline_at_millis: None,
            },
            Vec::new(),
            1,
        )
        .await
        .unwrap();
    assert!(approvals.expire_overdue(u64::MAX).await.unwrap().is_empty());
    assert_eq!(task_status(&pool, "task").await, "waiting_approval");
}

/// C-10: `ApprovalControl` converts `ask_timeout` into the persisted deadline.
#[tokio::test]
async fn c10_approval_control_persists_the_deadline() {
    use octog::contracts::models::{ApprovalId, TaskId};
    use octog::kernel::scoped_token::ScopedTokenManager;
    use octog::runtime::approval_control::{ApprovalControl, ApprovalRequest};
    use std::sync::Mutex;

    let (pool, _t) = pool().await;
    seed_task(&pool, "task", "running").await;
    let approvals =
        octog::adapters::storage::sqlite::approvals::SqliteApprovalRepository::new(pool.clone());
    let tasks = SqliteTaskLedger::new(pool.clone());
    let gate = ApprovalControl::new(
        approvals.clone(),
        tasks,
        Arc::new(Mutex::new(ScopedTokenManager::new())),
    )
    .with_ask_timeout_millis(Some(1_000));
    gate.request(ApprovalRequest {
        task_id: TaskId::new("task"),
        attempt_id: octog::contracts::models::AttemptId::new("att-task"),
        approval_id: ApprovalId::new("ap"),
        worktree_head: "head".to_string(),
        snapshot_hash: "snap".to_string(),
        now_millis: 5_000,
        revoked_tokens: Vec::new(),
    })
    .await
    .unwrap();
    assert_eq!(
        approvals
            .get(&ApprovalId::new("ap"))
            .await
            .unwrap()
            .deadline_at_millis,
        Some(6_000)
    );
}

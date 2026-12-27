// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! RFC 0095 part A. The host simulates a verified principal and an evidence registry.
//! The HTTP handlers, ownership lookup, review service and SQLite transaction are real.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::Body;
use axum::http::{Extensions, HeaderMap, Request, StatusCode};
use http_body_util::BodyExt;
use octog::adapters::http::operation_review::{HostUnavailable, ReviewGrant, ReviewHost, router};
use octog::adapters::storage::sqlite::open;
use octog::bootstrap::Config;
use octog::bootstrap::composition_root::{ToolGovernance, build_persistent_with_review_host};
use octog::contracts::errors::StorageError;
use octog::contracts::models::{
    OperationId, OperationReviewEvidenceType as Evidence, OperationReviewId,
    OperationReviewOutcome as Outcome,
};
use octog::contracts::operation_review::{ReviewTarget, ReviewTargetLookup};
use octog::contracts::ports::OperationReviewRequest;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tower::ServiceExt;

const PATH: &str = "/api/operations/op/review";

#[derive(Clone)]
struct Principal {
    name: &'static str,
    scope: &'static str,
}

#[derive(Default)]
struct Host {
    next_id: AtomicUsize,
    unavailable_clock: bool,
    change_binding: Option<Arc<std::sync::OnceLock<SqlitePool>>>,
}

#[async_trait::async_trait]
impl ReviewHost for Host {
    async fn authorize(
        &self,
        _: &OperationId,
        _: &HeaderMap,
        extensions: &Extensions,
    ) -> Result<Option<ReviewGrant>, HostUnavailable> {
        Ok(extensions.get::<Principal>().map(|actor| ReviewGrant {
            operation_id: OperationId::new(actor.scope),
            reviewer: actor.name.into(),
            review_id: OperationReviewId::new(format!(
                "review-{}",
                self.next_id.fetch_add(1, Ordering::Relaxed)
            )),
        }))
    }

    fn now_millis(&self) -> Result<u64, HostUnavailable> {
        if self.unavailable_clock {
            Err(HostUnavailable)
        } else {
            Ok(27)
        }
    }

    async fn verify_evidence(
        &self,
        target: &ReviewTarget,
        request: &OperationReviewRequest,
    ) -> Result<bool, HostUnavailable> {
        if let Some(db) = &self.change_binding {
            // Simulate a concurrent change after the host loaded the evidence context.
            sqlx::query("UPDATE operations SET args_hash = 'replaced' WHERE id = 'op'")
                .execute(db.get().unwrap())
                .await
                .unwrap();
        }
        let expected = match request.evidence_ref.as_str() {
            "ev-success" => (Evidence::ReadOnlyExternalQuery, Outcome::ConfirmedSuccess),
            "ev-failure" => (Evidence::IdempotentResultQuery, Outcome::ConfirmedFailure),
            "ev-closed" => (Evidence::HumanVoucher, Outcome::ManuallyClosed),
            "ev-offline" => return Err(HostUnavailable),
            reference if reference == "z".repeat(512) => {
                (Evidence::ReadOnlyExternalQuery, Outcome::ConfirmedSuccess)
            }
            _ => return Ok(false),
        };
        Ok(target.operation_id.as_str() == "op"
            && target.task_id.as_str() == "task"
            && target.attempt_id.as_str() == "attempt"
            && target.tool_name == "publish"
            && target.args_hash == "digest"
            && (request.evidence_type, request.outcome) == expected)
    }
}

fn success() -> Value {
    json!({"outcome":"ConfirmedSuccess","evidence_type":"ReadOnlyExternalQuery","evidence_ref":"ev-success"})
}

fn request(path: &str, body: impl Into<Body>) -> Request<Body> {
    let mut request = Request::post(path)
        .header("content-type", "application/json")
        .header("x-reviewer", "forged")
        .body(body.into())
        .unwrap();
    request.extensions_mut().insert(Principal {
        name: "operator",
        scope: "op",
    });
    request
}

async fn send(router: &Router, request: Request<Body>) -> StatusCode {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let code = match status {
        StatusCode::NO_CONTENT => {
            assert!(bytes.is_empty());
            return status;
        }
        StatusCode::UNAUTHORIZED => "unauthorized",
        StatusCode::NOT_FOUND => "not_found",
        StatusCode::CONFLICT => "review_conflict",
        StatusCode::UNPROCESSABLE_ENTITY => "invalid_request",
        StatusCode::SERVICE_UNAVAILABLE => "service_unavailable",
        _ => panic!("unexpected status {status}"),
    };
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!({"error":code})
    );
    status
}

async fn post(router: &Router, body: Value) -> StatusCode {
    send(router, request(PATH, body.to_string())).await
}

async fn fixture(host: Host) -> (tempfile::TempDir, Router, SqlitePool) {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::new(dir.path());
    let (mut composition, _publisher) =
        build_persistent_with_review_host(&config, ToolGovernance::default(), Arc::new(host))
            .await
            .unwrap();
    let db = open(&config.database_path()).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO sessions (id, created_at) VALUES ('session', 1);
         INSERT INTO tasks (id,status,created_at,updated_at) VALUES ('task','needs_human_check',1,1);
         INSERT INTO attempts (id,task_id,session_id,reason,started_at)
            VALUES ('attempt','task','session','initial',1);
         INSERT INTO operations (id,task_id,attempt_id,status,tool_name,args_hash,created_at)
            VALUES ('op','task','attempt','Unknown','publish','digest',1);
         INSERT INTO approvals (id,task_id,attempt_id,status,worktree_head,snapshot_hash,created_at)
            VALUES ('approval','task','attempt','approved','head','snapshot',1);
         INSERT INTO sandbox_tickets (id,approval_id,attempt_id,expires_at)
            VALUES ('ticket','approval','attempt',40000);
         INSERT INTO resource_locks (key,owner_task_id,owner_attempt_id,expires_at)
            VALUES ('resource','task','attempt',40000);",
    ).execute(&db).await.unwrap();
    (dir, composition.service().unwrap().router(), db)
}

#[derive(Debug, PartialEq, sqlx::FromRow)]
struct Snapshot {
    task: String,
    status: String,
    review_status: String,
    completed_at: Option<i64>,
    reviews: i64,
    events: i64,
    outbox: i64,
    approvals: i64,
    tickets: i64,
    locks: i64,
}

fn committed(task: &str, outcome: &str) -> Snapshot {
    Snapshot {
        task: task.into(),
        status: "Unknown".into(),
        review_status: outcome.into(),
        completed_at: None,
        reviews: 1,
        events: 1,
        outbox: 1,
        approvals: 0,
        tickets: 0,
        locks: 0,
    }
}

async fn snapshot(db: &SqlitePool) -> Snapshot {
    sqlx::query_as(
        "SELECT t.status AS task, o.status, o.review_status, o.completed_at,
            (SELECT COUNT(*) FROM operation_reviews) AS reviews,
            (SELECT COUNT(*) FROM task_events WHERE task_id = 'task') AS events,
            (SELECT COUNT(*) FROM outbox WHERE topic = 'task.operation_review') AS outbox,
            (SELECT COUNT(*) FROM approvals) AS approvals,
            (SELECT COUNT(*) FROM sandbox_tickets) AS tickets,
            (SELECT COUNT(*) FROM resource_locks) AS locks
         FROM tasks t JOIN operations o ON o.task_id=t.id WHERE o.id='op'",
    )
    .fetch_one(db)
    .await
    .unwrap()
}

#[tokio::test]
async fn decisions_preserve_execution_facts_and_commit_exactly_once() {
    for (outcome, kind, reference, status) in [
        (
            "ConfirmedSuccess",
            "ReadOnlyExternalQuery",
            "ev-success",
            "queued",
        ),
        (
            "ConfirmedFailure",
            "IdempotentResultQuery",
            "ev-failure",
            "cancelled",
        ),
        ("ManuallyClosed", "HumanVoucher", "ev-closed", "cancelled"),
    ] {
        let (_dir, router, db) = fixture(Host::default()).await;
        let initial = snapshot(&db).await;
        assert_eq!(
            (initial.approvals, initial.tickets, initial.locks),
            (1, 1, 1)
        );
        assert_eq!((initial.reviews, initial.events, initial.outbox), (0, 0, 0));
        let body = json!({"outcome":outcome, "evidence_type":kind, "evidence_ref":reference});
        assert_eq!(post(&router, body.clone()).await, StatusCode::NO_CONTENT);
        assert_eq!(post(&router, body).await, StatusCode::CONFLICT);
        assert_eq!(snapshot(&db).await, committed(status, outcome));
        let audit: (String, String, i64, String, String, String) = sqlx::query_as(
            "SELECT review_id,reviewer,reviewed_at,review_outcome,evidence_type,evidence_ref
             FROM operation_reviews WHERE operation_id='op'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(
            audit,
            (
                "review-0".into(),
                "operator".into(),
                27,
                outcome.into(),
                kind.into(),
                reference.into()
            )
        );
    }
}

#[tokio::test]
async fn malformed_or_unbound_evidence_cannot_change_any_review_state() {
    let (_dir, router, db) = fixture(Host::default()).await;
    let before = snapshot(&db).await;
    for (field, value) in [
        ("reviewer", json!("admin")),
        ("task_id", json!("other")),
        ("review_id", json!("id")),
        ("reviewed_at", json!(42)),
        ("outcome", json!("Succeeded")),
        ("outcome", json!("ManuallyClosed")),
        ("evidence_type", json!("HumanVoucher")),
        ("evidence_type", json!("Other")),
        ("evidence_ref", Value::Null),
        ("evidence_ref", json!(" ")),
        ("evidence_ref", json!("z".repeat(513))),
        ("evidence_ref", json!("ev-forged")),
        ("evidence_ref", json!("/path/private")),
    ] {
        let mut body = success();
        body[field] = value;
        assert_eq!(post(&router, body).await, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(snapshot(&db).await, before);
    }
    for raw in [
        "{",
        "{}",
        r#"["ConfirmedSuccess","ReadOnlyExternalQuery","ev-success"]"#,
        r#"{"outcome":"ConfirmedSuccess","outcome":"ConfirmedSuccess","evidence_type":"ReadOnlyExternalQuery","evidence_ref":"ev-success"}"#,
    ] {
        assert_eq!(
            send(&router, request(PATH, raw)).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(snapshot(&db).await, before);
    }
    assert_eq!(
        send(
            &router,
            request(&format!("{PATH}?force=true"), success().to_string())
        )
        .await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let mut unknown = request("/api/operations/missing/review", success().to_string());
    unknown
        .extensions_mut()
        .get_mut::<Principal>()
        .unwrap()
        .scope = "missing";
    assert_eq!(send(&router, unknown).await, StatusCode::NOT_FOUND);
    assert_eq!(snapshot(&db).await, before);

    let mut limit = success();
    limit["evidence_ref"] = json!("z".repeat(512));
    assert_eq!(post(&router, limit).await, StatusCode::NO_CONTENT);
    let persisted: String = sqlx::query_scalar("SELECT evidence_ref FROM operation_reviews")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(persisted, "z".repeat(512));
}

#[tokio::test]
async fn unauthorized_requests_never_reach_lookup_or_submit() {
    struct NoLookup;
    #[async_trait::async_trait]
    impl ReviewTargetLookup for NoLookup {
        async fn lookup(&self, _: &OperationId) -> Result<Option<ReviewTarget>, StorageError> {
            panic!("unauthorized lookup")
        }
    }
    let boundary = router(
        Some(Arc::new(Host::default())),
        Arc::new(NoLookup),
        Arc::new(|_, _| panic!("unauthorized submission")),
    );
    for actor in [
        None,
        Some(Principal {
            name: "",
            scope: "op",
        }),
        Some(Principal {
            name: "SyStEm:trusted",
            scope: "op",
        }),
        Some(Principal {
            name: "not sanitized",
            scope: "op",
        }),
        Some(Principal {
            name: "operator",
            scope: "other",
        }),
    ] {
        for body in ["{".to_string(), success().to_string()] {
            let mut forged = request(PATH, body);
            forged.extensions_mut().remove::<Principal>();
            forged.extensions_mut().insert(ReviewGrant {
                operation_id: OperationId::new("op"),
                reviewer: "forged".into(),
                review_id: OperationReviewId::new("grant"),
            });
            if let Some(p) = actor.clone() {
                forged.extensions_mut().insert(p);
            }
            assert_eq!(send(&boundary, forged).await, StatusCode::UNAUTHORIZED);
        }
    }
}

#[tokio::test]
async fn unavailable_host_and_storage_errors_are_sanitized_and_fail_closed() {
    let (_dir, router, db) = fixture(Host {
        unavailable_clock: true,
        ..Host::default()
    })
    .await;
    let before = snapshot(&db).await;
    assert_eq!(
        post(&router, success()).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(snapshot(&db).await, before);

    let (_dir, router, db) = fixture(Host::default()).await;
    let before = snapshot(&db).await;
    let mut body = success();
    body["evidence_ref"] = json!("ev-offline");
    assert_eq!(post(&router, body).await, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(snapshot(&db).await, before);
    sqlx::raw_sql(
        "CREATE TRIGGER stop_review BEFORE DELETE ON resource_locks
         BEGIN SELECT RAISE(ABORT,'sensitive details'); END;",
    )
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(
        post(&router, success()).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(snapshot(&db).await, before);
    sqlx::query("DROP TRIGGER stop_review")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(post(&router, success()).await, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn invalid_state_siblings_and_changed_binding_reject_the_whole_review() {
    let (_dir, router, db) = fixture(Host::default()).await;
    for setup in [
        "UPDATE tasks SET status='running'",
        "UPDATE tasks SET status='needs_human_check'; UPDATE operations SET status='Succeeded'",
        "UPDATE operations SET status='Unknown';
         INSERT INTO operations (id,task_id,attempt_id,status,tool_name,args_hash,created_at)
            VALUES ('second','task','attempt','Executing','other','hash',2)",
        "UPDATE operations SET status='Unknown' WHERE id='second'",
    ] {
        sqlx::raw_sql(setup).execute(&db).await.unwrap();
        let before = snapshot(&db).await;
        for (outcome, kind, reference) in [
            ("ConfirmedSuccess", "ReadOnlyExternalQuery", "ev-success"),
            ("ConfirmedFailure", "IdempotentResultQuery", "ev-failure"),
            ("ManuallyClosed", "HumanVoucher", "ev-closed"),
        ] {
            let body = json!({"outcome":outcome,"evidence_type":kind,"evidence_ref":reference});
            assert_eq!(post(&router, body).await, StatusCode::CONFLICT);
            assert_eq!(snapshot(&db).await, before);
        }
    }

    let drift = Arc::new(std::sync::OnceLock::new());
    let (_dir, router, db) = fixture(Host {
        change_binding: Some(drift.clone()),
        ..Host::default()
    })
    .await;
    drift.set(db.clone()).unwrap();
    let before = snapshot(&db).await;
    assert_eq!(post(&router, success()).await, StatusCode::CONFLICT);
    assert_eq!(snapshot(&db).await, before);
}

#[tokio::test]
async fn simultaneous_reviews_only_commit_once() {
    let (_dir, router, db) = fixture(Host::default()).await;
    let (a, b) = tokio::join!(post(&router, success()), post(&router, success()));
    let mut results = [a, b];
    results.sort();
    assert_eq!(results, [StatusCode::NO_CONTENT, StatusCode::CONFLICT]);
    assert_eq!(snapshot(&db).await, committed("queued", "ConfirmedSuccess"));
}

// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Startup reconciliation through the actual persistent service. No external requests.

use octog::contracts::reconciliation::{
    Candidate, Evidence, ExternalBinding, LookupError, SideEffectVerifier, Verification,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

use std::sync::Arc;
use std::time::Duration;

use octog::adapters::storage::sqlite::ledger::SqliteOperationLedger;
use octog::adapters::storage::sqlite::open;
use octog::bootstrap::Config;
use octog::bootstrap::composition_root::{ToolGovernance, build_persistent_with_governance};
use octog::contracts::models::{AttemptId, OperationId, TaskId};
use octog::contracts::ports::{ToolOperationLedger, ToolOperationStart};
use sqlx::SqlitePool;
use tokio_util::sync::CancellationToken;

async fn interrupted() -> (tempfile::TempDir, Config) {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::new(dir.path());
    let db = open(&config.database_path()).await.unwrap();
    sqlx::migrate!("./migrations").run(&db).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO sessions (id, created_at) VALUES ('session', 1);
         INSERT INTO tasks (id, status, updated_at, created_at) VALUES ('task','running',1,1);
         INSERT INTO attempts (id,task_id,session_id,reason,started_at)
         VALUES ('attempt','task','session','initial',1);",
    )
    .execute(&db)
    .await
    .unwrap();
    SqliteOperationLedger::new(db.clone())
        .begin_tool_operation(ToolOperationStart {
            operation_id: OperationId::new("op"),
            task_id: TaskId::new("task"),
            attempt_id: AttemptId::new("attempt"),
            session_id: "session".into(),
            tool_name: "publish".into(),
            args_hash: "digest".into(),
            idempotency_key: Some("opaque-original-key".into()),
            timestamp_millis: 2,
        })
        .await
        .unwrap();
    db.close().await;
    (dir, config)
}

async fn state(db: &SqlitePool) -> (String, String, String, i64, i64, i64) {
    sqlx::query_as(
        "SELECT t.status,o.status,o.review_status,
                (SELECT COUNT(*) FROM operation_reviews),
                (SELECT COUNT(*) FROM task_events WHERE kind LIKE 'operation_review_%'),
                (SELECT COUNT(*) FROM outbox WHERE topic='task.operation_review')
         FROM operations o JOIN tasks t ON o.task_id=t.id WHERE o.id='op'",
    )
    .fetch_one(db)
    .await
    .unwrap()
}

async fn expect_outcome(governance: ToolGovernance, task: &str, verdict: &str) {
    let (_dir, config) = interrupted().await;
    let (mut composition, _publisher) = build_persistent_with_governance(&config, governance)
        .await
        .unwrap();
    let db = open(&config.database_path()).await.unwrap();
    assert_eq!(state(&db).await, suspended());
    // Install resources after recovery, which has its own orphan cleanup.
    sqlx::raw_sql(
        "INSERT INTO approvals(id,task_id,attempt_id,status,worktree_head,snapshot_hash,created_at)
           VALUES ('approval','task','attempt','approved','head','digest',3);
         INSERT INTO sandbox_tickets(id,approval_id,attempt_id,expires_at)
           VALUES ('ticket','approval','attempt',40000);
         INSERT INTO resource_locks(key,owner_task_id,owner_attempt_id,expires_at)
           VALUES ('resource','task','attempt',40000);",
    )
    .execute(&db)
    .await
    .unwrap();
    let stop = CancellationToken::new();
    let service = composition.service().unwrap();
    let worker = tokio::spawn(service.serve("127.0.0.1:0".parse().unwrap(), stop.clone()));
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while state(&db).await.3 == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    stop.cancel();
    worker.await.unwrap().unwrap();
    assert_eq!(
        state(&db).await,
        (task.into(), "Unknown".into(), verdict.into(), 1, 1, 1)
    );
    let (reviewer, kind, reference) = sqlx::query_as::<_, (String, String, String)>(
        "SELECT reviewer,evidence_type,evidence_ref FROM operation_reviews",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(reviewer, "system:receipts");
    assert_eq!(kind, "ReadOnlyExternalQuery");
    assert!(reference.starts_with("sha256:") && reference.len() == 71);
    let safe: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT 1 FROM task_events WHERE payload LIKE '%opaque-original-key%' OR payload LIKE '%private-receipt%')
          AND NOT EXISTS(SELECT 1 FROM outbox WHERE payload LIKE '%opaque-original-key%' OR payload LIKE '%private-receipt%')
          AND NOT EXISTS(SELECT 1 FROM approvals)
          AND NOT EXISTS(SELECT 1 FROM sandbox_tickets)
          AND NOT EXISTS(SELECT 1 FROM resource_locks)
          AND (SELECT COUNT(*) FROM operations)=1 AND (SELECT completed_at IS NULL FROM operations WHERE id='op')"
    ).fetch_one(&db).await.unwrap();
    assert!(safe);
}

fn suspended() -> (String, String, String, i64, i64, i64) {
    (
        "needs_human_check".into(),
        "Unknown".into(),
        "Unreviewed".into(),
        0,
        0,
        0,
    )
}

#[tokio::test]
async fn unique_success_returns_to_scheduler_without_replay() {
    expect_outcome(declared(true), "queued", "ConfirmedSuccess").await;
}

#[tokio::test]
async fn authoritative_absence_cancels_without_rewriting_execution() {
    expect_outcome(declared(false), "cancelled", "ConfirmedFailure").await;
}

#[derive(Clone, Copy)]
enum Reply {
    Published,
    Absent,
    Error(LookupError),
    Incomplete,
    Empty,
    Mismatched,
    Unverified,
    Paused,
}

struct Script {
    reply: Reply,
    reads: AtomicUsize,
    started: Notify,
    release: Notify,
    returned: Notify,
    account_changed: std::sync::atomic::AtomicBool,
}

impl Script {
    fn new(reply: Reply) -> Arc<Self> {
        Arc::new(Self {
            reply,
            reads: AtomicUsize::new(0),
            started: Notify::new(),
            release: Notify::new(),
            returned: Notify::new(),
            account_changed: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn governance(self: &Arc<Self>) -> ToolGovernance {
        ToolGovernance::new()
            .with_verifier("receipts", self.clone())
            .with_verifier_binding("publish", "receipts")
    }
}

fn declared(success: bool) -> ToolGovernance {
    Script::new(if success {
        Reply::Published
    } else {
        Reply::Absent
    })
    .governance()
}

#[async_trait::async_trait]
impl SideEffectVerifier for Script {
    fn binding(&self, candidate: &Candidate) -> Option<ExternalBinding> {
        // The fixture has one independently recorded transmission.
        if candidate.operation_id.as_str() != "op"
            || candidate.task_id.as_str() != "task"
            || candidate.attempt_id.as_str() != "attempt"
            || candidate.tool_name != "publish"
            || candidate.args_hash != "digest"
            || candidate.idempotency_key != "opaque-original-key"
        {
            return None;
        }
        Some(ExternalBinding {
            candidate: candidate.clone(),
            account: if self.account_changed.load(Ordering::SeqCst) {
                "replaced"
            } else {
                "original"
            }
            .into(),
            target: "target".into(),
            transmitted_key: "opaque-original-key".into(),
        })
    }

    async fn lookup(&self, binding: &ExternalBinding) -> Result<Verification, LookupError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        if matches!(self.reply, Reply::Paused) {
            self.release.notified().await;
        }
        self.returned.notify_one();
        let mut binding = binding.clone();
        if matches!(self.reply, Reply::Mismatched) {
            binding.account = "other".into();
        }
        let evidence = match self.reply {
            Reply::Error(error) => return Err(error),
            Reply::Empty => Evidence::Inconclusive,
            Reply::Absent | Reply::Incomplete => Evidence::Absent {
                authoritative: true,
                exact: true,
                full_window: true,
                visibility_elapsed: true,
                processing_excluded: true,
                expiry_excluded: true,
                deletion_excluded: true,
                late_effects_excluded: true,
            },
            _ => Evidence::Success {
                external_id: "private-receipt".into(),
                id_verified: !matches!(self.reply, Reply::Unverified),
                matches: 1,
                final_receipt: true,
            },
        };
        Ok(Verification {
            binding,
            authorized: true,
            healthy: true,
            complete: !matches!(self.reply, Reply::Incomplete),
            evidence,
        })
    }
}

async fn exercise(config: &Config, script: &Arc<Script>) {
    let (mut app, _publisher) = build_persistent_with_governance(config, script.governance())
        .await
        .unwrap();
    let stop = CancellationToken::new();
    let worker = tokio::spawn(
        app.service()
            .unwrap()
            .serve("127.0.0.1:0".parse().unwrap(), stop.clone()),
    );
    tokio::time::timeout(Duration::from_secs(5), script.started.notified())
        .await
        .expect("one declared lookup");
    stop.cancel();
    worker.await.unwrap().unwrap();
    assert_eq!(script.reads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn query_failures_are_never_authoritative_absence() {
    use LookupError::*;
    for error in [
        Timeout,
        Server,
        Unauthorized,
        Forbidden,
        Captcha,
        Malformed,
        Selector,
        Transport,
    ] {
        let (_dir, config) = interrupted().await;
        exercise(&config, &Script::new(Reply::Error(error))).await;
        let db = open(&config.database_path()).await.unwrap();
        assert_eq!(state(&db).await, suspended());
        db.close().await;
    }
}

#[tokio::test]
async fn incomplete_or_untrusted_results_stay_with_the_operator() {
    for reply in [
        Reply::Incomplete,
        Reply::Empty,
        Reply::Mismatched,
        Reply::Unverified,
    ] {
        let (_dir, config) = interrupted().await;
        exercise(&config, &Script::new(reply)).await;
        let db = open(&config.database_path()).await.unwrap();
        assert_eq!(state(&db).await, suspended());
        db.close().await;
    }
}

#[tokio::test]
async fn invalid_declarations_fail_before_recovery() {
    let (_dir, config) = interrupted().await;
    let reader = Script::new(Reply::Published);
    for governance in [
        ToolGovernance::new().with_verifier_binding("publish", "missing"),
        reader
            .governance()
            .with_verifier_binding("publish", "receipts"),
        reader
            .governance()
            .with_verifier("receipts", reader.clone()),
        reader.governance().with_verifier_binding("*", "receipts"),
        reader
            .governance()
            .with_verifier_binding("call_mcp_tool", "receipts"),
    ] {
        assert!(matches!(
            build_persistent_with_governance(&config, governance).await,
            Err(octog::contracts::errors::StorageError::InvalidConfiguration { .. })
        ));
    }
    let db = open(&config.database_path()).await.unwrap();
    assert_eq!(state(&db).await.1, "Executing");
    assert_eq!(reader.reads.load(Ordering::SeqCst), 0);
}

async fn wait(signal: &Notify) {
    tokio::time::timeout(Duration::from_secs(5), signal.notified())
        .await
        .expect("lookup checkpoint");
}

async fn start_paused(
    config: &Config,
    script: &Arc<Script>,
) -> (CancellationToken, tokio::task::JoinHandle<()>) {
    let (mut app, _publisher) = build_persistent_with_governance(config, script.governance())
        .await
        .unwrap();
    let stop = CancellationToken::new();
    let shutdown = stop.clone();
    let worker = tokio::spawn(async move {
        app.service()
            .unwrap()
            .serve("127.0.0.1:0".parse().unwrap(), shutdown)
            .await
            .unwrap();
    });
    wait(&script.started).await;
    (stop, worker)
}

#[tokio::test]
async fn transaction_rechecks_binding_suspension_and_siblings_after_lookup() {
    for change in [
        "UPDATE operations SET idempotency_key='new-key'",
        "UPDATE operations SET args_hash='changed'",
        "UPDATE task_events SET payload='{}' WHERE kind='reconciled'",
        "INSERT INTO task_events(task_id,seq,kind,payload,created_at) VALUES ('task',99,'other_hold','{}',9)",
        "INSERT INTO approvals(id,task_id,attempt_id,status,worktree_head,snapshot_hash,created_at)
           VALUES ('approval','task','attempt','requested','head','hash',3)",
        "INSERT INTO operations(id,task_id,attempt_id,status,args_hash,tool_name,created_at)
           VALUES ('pending','task','attempt','Pending','h','other',3)",
        "INSERT INTO operations(id,task_id,attempt_id,status,review_status,args_hash,tool_name,created_at)
           VALUES ('prior','task','attempt','Unknown','ConfirmedSuccess','h','other',3)",
        "CREATE TRIGGER reject_audit BEFORE INSERT ON outbox WHEN NEW.topic='task.operation_review'
           BEGIN SELECT RAISE(ABORT, 'injected'); END",
    ] {
        let (_dir,config)=interrupted().await;
        let script=Script::new(Reply::Paused);
        let (stop,worker)=start_paused(&config,&script).await;
        let db=open(&config.database_path()).await.unwrap();
        // A second writer must succeed during lookup. A pre-query guard alone would miss it.
        sqlx::raw_sql(change).execute(&db).await.unwrap();
        script.release.notify_one();
        wait(&script.returned).await;
        stop.cancel();
        worker.await.unwrap();
        assert_eq!(state(&db).await,suspended(),"{change}");
        db.close().await;
    }
}

#[tokio::test]
async fn cancelled_lookup_can_run_on_a_new_boot_but_committed_decision_cannot() {
    let (_dir, config) = interrupted().await;
    let script = Script::new(Reply::Paused);
    let (stop, worker) = start_paused(&config, &script).await;
    stop.cancel();
    worker.await.unwrap();
    assert_eq!(script.reads.load(Ordering::SeqCst), 1);
    let db = open(&config.database_path()).await.unwrap();
    assert_eq!(state(&db).await, suspended());
    db.close().await;
    let success = Script::new(Reply::Published);
    exercise(&config, &success).await;
    let db = open(&config.database_path()).await.unwrap();
    let committed = state(&db).await;
    assert_eq!(
        committed,
        (
            "queued".into(),
            "Unknown".into(),
            "ConfirmedSuccess".into(),
            1,
            1,
            1
        )
    );
    db.close().await;
    assert_skipped(&config, success.governance()).await;
    assert_eq!(success.reads.load(Ordering::SeqCst), 1);
    let db = open(&config.database_path()).await.unwrap();
    assert_eq!(state(&db).await, committed);
}

async fn assert_skipped(config: &Config, governance: ToolGovernance) {
    let (mut app, _publisher) = build_persistent_with_governance(config, governance)
        .await
        .unwrap();
    let stop = CancellationToken::new();
    let on_start = stop.clone();
    // Register an observer after the reconciliation task. Returning from serve joins all tasks.
    let service = app.service().unwrap().with_task(move |_| {
        Box::pin(async move {
            tokio::task::yield_now().await;
            on_start.cancel();
        })
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        service.serve("127.0.0.1:0".parse().unwrap(), stop),
    )
    .await
    .unwrap()
    .unwrap();
}

#[tokio::test]
async fn no_declared_binding_or_no_proof_of_the_sole_cause_means_no_query() {
    for change in [
        "UPDATE operations SET idempotency_key=NULL",
        "UPDATE operations SET idempotency_key='unattested'",
        "UPDATE tasks SET status='waiting_approval'",
        "UPDATE tasks SET status='waiting_children'",
        "UPDATE tasks SET status='needs_human_check'",
        "UPDATE operations SET tool_name='other'",
        "INSERT INTO approvals(id,task_id,attempt_id,status,worktree_head,snapshot_hash,created_at)
           VALUES ('approval','task','attempt','requested','head','hash',3)",
        "INSERT INTO operations(id,task_id,attempt_id,status,args_hash,tool_name,created_at)
           VALUES ('other','task','attempt','Executing','h','other',3)",
    ] {
        let (_dir, config) = interrupted().await;
        let db = open(&config.database_path()).await.unwrap();
        sqlx::raw_sql(change).execute(&db).await.unwrap();
        db.close().await;
        let script = Script::new(Reply::Published);
        assert_skipped(&config, script.governance()).await;
        let db = open(&config.database_path()).await.unwrap();
        assert_eq!(state(&db).await, suspended(), "{change}");
        assert_eq!(script.reads.load(Ordering::SeqCst), 0, "{change}");
        db.close().await;
    }
    let (_dir, config) = interrupted().await;
    let script = Script::new(Reply::Published);
    assert_skipped(
        &config,
        ToolGovernance::new().with_verifier("receipts", script.clone()),
    )
    .await;
    assert_eq!(script.reads.load(Ordering::SeqCst), 0);
    let db = open(&config.database_path()).await.unwrap();
    sqlx::query(
        "INSERT INTO operations(id,task_id,attempt_id,status,args_hash,tool_name,created_at)
           VALUES ('other','task','attempt','Succeeded','h','other',3)",
    )
    .execute(&db)
    .await
    .unwrap();
    db.close().await;
    exercise(&config, &script).await;
    let db = open(&config.database_path()).await.unwrap();
    assert_eq!(state(&db).await.2, "ConfirmedSuccess");
}

#[tokio::test]
async fn changed_external_scope_after_lookup_blocks_a_stale_receipt() {
    let (_dir, config) = interrupted().await;
    let script = Script::new(Reply::Paused);
    let (stop, worker) = start_paused(&config, &script).await;
    script.account_changed.store(true, Ordering::SeqCst);
    script.release.notify_one();
    wait(&script.returned).await;
    stop.cancel();
    worker.await.unwrap();
    let db = open(&config.database_path()).await.unwrap();
    assert_eq!(state(&db).await, suspended());
}

#[tokio::test]
async fn failure_after_lookup_rolls_back_and_only_a_fresh_boot_can_retry() {
    let (_dir, config) = interrupted().await;
    let script = Script::new(Reply::Published);
    let db = open(&config.database_path()).await.unwrap();
    sqlx::raw_sql(
        "CREATE TRIGGER fail_before_commit BEFORE INSERT ON outbox
        WHEN NEW.topic='task.operation_review' BEGIN SELECT RAISE(ABORT,'fault'); END",
    )
    .execute(&db)
    .await
    .unwrap();
    exercise(&config, &script).await;
    assert_eq!(state(&db).await, suspended());
    sqlx::query("DROP TRIGGER fail_before_commit")
        .execute(&db)
        .await
        .unwrap();
    db.close().await;
    let second = Script::new(Reply::Published);
    exercise(&config, &second).await;
    let db = open(&config.database_path()).await.unwrap();
    assert_eq!(
        state(&db).await,
        (
            "queued".into(),
            "Unknown".into(),
            "ConfirmedSuccess".into(),
            1,
            1,
            1
        )
    );
}

#[tokio::test]
async fn manual_commit_wins_while_system_lookup_is_in_flight() {
    use axum::http::{Extensions, HeaderMap, Request, StatusCode};
    use octog::adapters::http::operation_review::{HostUnavailable, ReviewGrant, ReviewHost};
    use octog::bootstrap::composition_root::build_persistent_with_review_host;
    use octog::contracts::models::{
        OperationReviewEvidenceType, OperationReviewId, OperationReviewOutcome,
    };
    use octog::contracts::operation_review::ReviewTarget;
    use octog::contracts::ports::OperationReviewRequest;
    use tower::ServiceExt;

    #[derive(Clone)]
    struct Authenticated;
    struct Host;
    #[async_trait::async_trait]
    impl ReviewHost for Host {
        async fn authorize(
            &self,
            id: &OperationId,
            _: &HeaderMap,
            extensions: &Extensions,
        ) -> Result<Option<ReviewGrant>, HostUnavailable> {
            Ok(extensions
                .get::<Authenticated>()
                .filter(|_| id.as_str() == "op")
                .map(|_| ReviewGrant {
                    operation_id: id.clone(),
                    reviewer: "operator-1".into(),
                    review_id: OperationReviewId::new("r-1"),
                }))
        }
        async fn verify_evidence(
            &self,
            target: &ReviewTarget,
            request: &OperationReviewRequest,
        ) -> Result<bool, HostUnavailable> {
            Ok(target.operation_id.as_str() == "op"
                && target.task_id.as_str() == "task"
                && target.attempt_id.as_str() == "attempt"
                && target.tool_name == "publish"
                && target.args_hash == "digest"
                && request.evidence_type == OperationReviewEvidenceType::HumanVoucher
                && request.outcome == OperationReviewOutcome::ManuallyClosed
                && request.evidence_ref == "voucher-1")
        }
        fn now_millis(&self) -> Result<u64, HostUnavailable> {
            Ok(12)
        }
    }

    let (_dir, config) = interrupted().await;
    let script = Script::new(Reply::Paused);
    let (mut app, _publisher) =
        build_persistent_with_review_host(&config, script.governance(), Arc::new(Host))
            .await
            .unwrap();
    let service = app.service().unwrap();
    let router = service.router();
    let stop = CancellationToken::new();
    let worker = tokio::spawn(service.serve("127.0.0.1:0".parse().unwrap(), stop.clone()));
    wait(&script.started).await;
    let request=Request::post("/api/operations/op/review")
        .header("content-type","application/json").extension(Authenticated)
        .body(axum::body::Body::from(r#"{"outcome":"ManuallyClosed","evidence_type":"HumanVoucher","evidence_ref":"voucher-1"}"#)).unwrap();
    assert_eq!(
        router.oneshot(request).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    script.release.notify_one();
    wait(&script.returned).await;
    stop.cancel();
    worker.await.unwrap().unwrap();
    let db = open(&config.database_path()).await.unwrap();
    assert_eq!(
        state(&db).await,
        (
            "cancelled".into(),
            "Unknown".into(),
            "ManuallyClosed".into(),
            1,
            1,
            1
        )
    );
}

// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! The structured log surface: `tracing` event and span fields, the Phase 7 metrics export and
//! the notice headline, which is the one log line the product sanitises before it leaves the
//! ledger.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use octog::adapters::storage::sqlite;
use octog::adapters::storage::sqlite::signals::SqliteSignalRepository;
use octog::contracts::models::TaskStatus;
use octog::contracts::monitoring::{
    EngineStatusSummary, ResourceLeaseStatus, RuntimeQueueSummary, RuntimeRecentError,
    RuntimeSnapshot, TaskStatusCount, TaskStatusSummary,
};
use octog::contracts::signals::{
    SignalSourceError, SignalSourceId, SignalSourceKind, SignalSourcePort, SourceCursor,
};
use octog::kernel::notice_headline::{
    CREDENTIAL_MARKER, MAX_NOTICE_HEADLINE_BYTES, PATH_MARKER, REDACTED_MARKER,
    sanitise_notice_headline,
};
use octog::runtime::observability::export_metrics;
use octog::runtime::signal_monitor::{SignalMonitor, WatcherSource, WatcherTiming};
use tokio_util::sync::CancellationToken;

use super::support::{
    CANARY, Capture, CapturedKind, SECRETS, assert_no_canary, assert_no_secret, find_secret, secret,
};

/// A source whose every poll fails with the error it was built with.
struct FailingSource {
    error: SignalSourceError,
    polls: AtomicUsize,
}

#[async_trait]
impl SignalSourcePort for FailingSource {
    async fn poll(
        &self,
        _cursor: Option<&SourceCursor>,
    ) -> Result<octog::contracts::signals::SourcePoll, SignalSourceError> {
        self.polls.fetch_add(1, Ordering::SeqCst);
        Err(self.error.clone())
    }
}

/// Runs the real monitor over the real SQLite signal repository until one poll has failed, and
/// returns what the thread-local capture recorded.
async fn capture_poll_failure(error: SignalSourceError) -> Vec<super::support::Captured> {
    let directory = tempfile::TempDir::new().expect("temporary directory");
    let pool = sqlite::open(&directory.path().join("octog.db"))
        .await
        .expect("open the ledger");
    sqlite::migration_delta_after_second_run(&pool)
        .await
        .expect("run the migrations");
    let source = Arc::new(FailingSource {
        error,
        polls: AtomicUsize::new(0),
    });
    let watcher_source = WatcherSource::new(
        SignalSourceId::new("synthetic").expect("source id"),
        SignalSourceKind::Directory,
        Some(directory.path().display().to_string()),
        None,
        source.clone(),
    )
    .expect("source metadata");
    let monitor = Arc::new(
        SignalMonitor::new(
            vec![watcher_source],
            Arc::new(SqliteSignalRepository::new(pool)),
            WatcherTiming::new(Duration::from_secs(10)).expect("timing"),
            Arc::new(|| 1_700_000_000_000),
        )
        .expect("monitor"),
    );

    let capture = Capture::install();
    let shutdown = CancellationToken::new();
    let run = tokio::spawn(monitor.clone().run(shutdown.clone()));
    // Wait for the event of the failed poll itself, not for the first record of any kind: a
    // record that the monitor writes earlier does not say that the failure was logged. The
    // wait is bounded, so a monitor that never logs the failure fails the test.
    let deadline = Instant::now() + Duration::from_secs(20);
    while !capture.records().iter().any(is_poll_failure) {
        assert!(
            Instant::now() < deadline,
            "the monitor did not log the failed poll ({} polls)",
            source.polls.load(Ordering::SeqCst)
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    shutdown.cancel();
    run.await.expect("the monitor stops");

    assert!(
        source.polls.load(Ordering::SeqCst) >= 1,
        "the failure must come from a real poll"
    );
    capture.records()
}

/// The event that reports a failed poll: the only record this test judges.
fn is_poll_failure(record: &super::support::Captured) -> bool {
    record.kind == CapturedKind::Event && record.values("message") == ["signal source poll failed"]
}

/// Fail-closed: a poll fails with an error whose reason carries a credential, a URL credential,
/// a private path or raw transcript material. The event keeps the error class and drops the
/// reason, so no field carries the material.
#[tokio::test]
async fn a04_poll_failures_are_logged_as_a_class_without_the_reason() {
    // (the error class of the log event, how the error is built, the class label)
    type Class = (&'static str, fn(String) -> SignalSourceError, &'static str);
    let classes: &[Class] = &[
        (
            "transport",
            |reason| SignalSourceError::Transport { reason },
            "transport",
        ),
        (
            "malformed",
            |reason| SignalSourceError::Malformed { reason },
            "malformed",
        ),
        (
            "too_large",
            |reason| SignalSourceError::TooLarge { reason },
            "too large",
        ),
        (
            "timeout",
            |reason| SignalSourceError::Timeout { reason },
            "timeout",
        ),
        (
            "forbidden_target",
            |reason| SignalSourceError::ForbiddenTarget { reason },
            "forbidden target",
        ),
    ];

    for (expected_class, build, label) in classes {
        for fixture in SECRETS {
            let error = build(format!("fetching {0} failed for {0}", fixture.value));
            let records = capture_poll_failure(error).await;

            // Every record of the run is judged, and each failed poll is judged on its own. A
            // later poll that fails before the monitor stops adds an event that must satisfy
            // the same rules; it must not turn the count into a race.
            let failures: Vec<_> = records
                .iter()
                .filter(|record| is_poll_failure(record))
                .collect();
            assert!(
                !failures.is_empty(),
                "the failed poll is logged ({label}, {})",
                fixture.kind
            );
            for event in &failures {
                assert_eq!(
                    event.values("message"),
                    ["signal source poll failed"],
                    "the failure is logged with its fixed message"
                );
                assert_eq!(event.level, "WARN");
                let names: Vec<&str> = event
                    .fields
                    .iter()
                    .map(|field| field.name.as_str())
                    .collect();
                assert_eq!(
                    names,
                    ["message", "source_id", "error_class"],
                    "the reason of the failure is not a log field"
                );
                assert_eq!(event.values("source_id"), ["synthetic"]);
                assert_eq!(
                    event.values("error_class"),
                    [*expected_class],
                    "{label} must map to its class"
                );
            }
            for record in &records {
                for field in &record.fields {
                    assert_no_secret(&field.name, "a log field name");
                    assert_no_secret(&field.value, "a log field value");
                    assert_no_canary(&field.value, "a log field value");
                }
            }
        }
    }
}

/// Harness sensitivity for events: the capture sees a field that carries the material, so the
/// absence asserted above is a property of the product and not of a blind capture.
#[test]
fn the_capture_sees_a_secret_recorded_as_an_event_field() {
    let capture = Capture::install();
    tracing::info!(token = %secret("bearer token"), "sentinel event");
    tracing::info!(%CANARY, "sentinel message field");

    let leaked = capture.leaked_fields();
    assert_eq!(
        leaked.len(),
        2,
        "one named field and one message field must be seen: {leaked:?}"
    );
}

#[tracing::instrument]
fn instrumented_with_arguments(token: &str, count: usize) {
    let _ = (token, count);
}

#[tracing::instrument(skip_all)]
fn instrumented_skipping_arguments(token: &str, count: usize) {
    let _ = (token, count);
}

/// Span fields, including the values `#[instrument]` records on its own. The product has no span
/// call site today, so this is the sensitivity check of the boundary: a span that lets
/// `#[instrument]` record a credential is seen, and one that skips the argument is not.
#[test]
fn the_capture_sees_fields_recorded_automatically_by_instrument() {
    let token = secret("key assignment");

    let capture = Capture::install();
    instrumented_with_arguments(token, 7);
    let records = capture.records();
    let spans: Vec<_> = records
        .iter()
        .filter(|record| record.kind == CapturedKind::Span)
        .collect();
    assert_eq!(spans.len(), 1, "one instrumented call creates one span");
    assert_eq!(spans[0].name, "instrumented_with_arguments");
    assert!(
        spans[0].values("token").contains(&token),
        "the capture must see an argument recorded automatically: {:?}",
        spans[0].fields
    );
    assert_eq!(spans[0].values("count"), ["7"]);
    assert_eq!(capture.leaked_fields().len(), 1);

    let capture = Capture::install();
    instrumented_skipping_arguments(token, 7);
    let records = capture.records();
    assert_eq!(records.len(), 1, "the span itself is still recorded");
    assert!(capture.leaked_fields().is_empty(), "{records:?}");

    let capture = Capture::install();
    let span = tracing::info_span!("late", token = tracing::field::Empty);
    span.record("token", token);
    let records = capture.records();
    assert_eq!(records.len(), 1);
    assert_eq!(
        capture.leaked_fields().len(),
        1,
        "a field recorded after the span was created must be seen: {records:?}"
    );
}

/// Fail-closed: free text that reaches the runtime snapshot is never written to the metrics
/// export. Only counters, enumerations and engine labels leave the runtime.
#[test]
fn a04_metrics_export_leaves_free_text_of_the_snapshot_out() {
    let snapshot = RuntimeSnapshot {
        tasks: TaskStatusSummary {
            counts: vec![TaskStatusCount {
                status: TaskStatus::Running,
                count: 0,
            }],
            current_task_id: Some(secret("Unix private path").to_string()),
            recent_failed_task_id: Some(CANARY.to_string()),
            recent_failed_at_millis: None,
        },
        queue: RuntimeQueueSummary {
            pending_submissions: 0,
            queued: 0,
            running: 0,
            held_resources: 0,
            capacity: [0; 3],
        },
        engines: EngineStatusSummary {
            registered: vec![String::new(), "acp:codex".to_string()],
            preferred: vec![],
            fallback: vec!["llm:synthetic".to_string()],
        },
        resources: vec![ResourceLeaseStatus {
            key: secret("Windows private path").to_string(),
            owner_task_id: secret("raw transcript").to_string(),
            owner_attempt_id: "attempt-synthetic-0001".to_string(),
            expires_at_millis: 0,
        }],
        recent_error: Some(RuntimeRecentError {
            source: secret("URL credential").to_string(),
            kind: secret("key assignment").to_string(),
            message: format!("failed with {CANARY}"),
            observed_at_millis: 0,
        }),
    };

    let exported = export_metrics(&snapshot);

    assert!(
        exported.contains("octog_tasks_total{status=\"running\"} 0"),
        "zero counters are exported: {exported}"
    );
    // Only counters and engine labels leave the runtime: the task ids, the resource keys and
    // the recent error of the snapshot are free text and are not exported.
    for free_text in [
        "task_id", "key=", "owner", "recent", "message", "source=", "kind=",
    ] {
        assert!(
            !exported.contains(free_text),
            "{free_text} is exported: {exported}"
        );
    }
    // The three label names are an enumeration each: a status, a queue tier and an engine id.
    for line in exported.lines() {
        let labels: Vec<&str> = line
            .split_once('{')
            .and_then(|(_, rest)| rest.split_once('}'))
            .map(|(labels, _)| labels.split(',').collect())
            .unwrap_or_default();
        assert!(
            labels.iter().all(|label| ["status=", "tier=", "engine="]
                .iter()
                .any(|known| label.starts_with(known))),
            "an unexpected label is exported: {line}"
        );
    }
    assert_no_secret(&exported, "the metrics export");
    assert_no_canary(&exported, "the metrics export");
    assert_eq!(exported.lines().count(), exported.matches('\n').count());
}

/// A-01: a headline without sensitive material is accepted unchanged.
#[test]
fn a01_headline_without_sensitive_material_is_unchanged() {
    for headline in [
        "the nightly build finished",
        "and/or 3/4 a:b c:/ / alone",
        "tokenizer=1 sk-short task bearer",
        "https://example.com:8443/releases",
        "task-01a28390-932f-7402-a647-abe49629cd3f done",
    ] {
        assert_eq!(sanitise_notice_headline(headline), headline);
    }
}

/// Redaction: credentials and URL credentials are replaced by the credential marker and the
/// rest of the line is kept.
#[test]
fn headline_credentials_are_redacted_and_the_rest_is_kept() {
    for fixture in SECRETS
        .iter()
        .filter(|fixture| !fixture.kind.contains("path") && fixture.kind != "raw transcript")
    {
        let headline = format!("build failed for {} in the nightly job", fixture.value);
        let sanitised = sanitise_notice_headline(&headline);

        assert!(
            sanitised.starts_with("build failed for "),
            "{}: the text before the credential is kept: {sanitised}",
            fixture.kind
        );
        assert!(
            sanitised.ends_with(" in the nightly job"),
            "{}: the text after the credential is kept: {sanitised}",
            fixture.kind
        );
        assert!(
            sanitised.contains(CREDENTIAL_MARKER),
            "{}: the credential marker is present: {sanitised}",
            fixture.kind
        );
        assert_no_secret(&sanitised, "the headline");
        assert_no_canary(&sanitised, "the headline");
    }

    // A-05: the documented output shapes do not change.
    assert_eq!(
        sanitise_notice_headline("token=abc123 /etc/passwd\u{1b}[31m"),
        "[credential] [path]"
    );
    assert_eq!(
        sanitise_notice_headline("clone https://bob:hunter2@host/x?y=1"),
        "clone https://[credential]host/x?y=1"
    );
    assert_eq!(
        sanitise_notice_headline("Password: hunter2 X-Api-Key: k1"),
        "[credential] [credential]"
    );
}

/// Redaction: private paths are replaced by the path marker.
#[test]
fn headline_private_paths_are_redacted_and_the_rest_is_kept() {
    for fixture in SECRETS
        .iter()
        .filter(|fixture| fixture.kind.contains("path"))
    {
        let headline = format!("deployed {} to staging", fixture.value);
        let sanitised = sanitise_notice_headline(&headline);

        assert_eq!(
            sanitised,
            format!("deployed {PATH_MARKER} to staging"),
            "{}",
            fixture.kind
        );
        assert_no_secret(&sanitised, "the headline");
        assert_no_canary(&sanitised, "the headline");
    }
}

/// Fail-closed: a headline whose sanitised form would still be too long is replaced as a whole.
#[test]
fn an_oversized_headline_fails_closed_to_the_whole_line_marker() {
    // Many short path tokens: each one grows from four bytes into the six-byte marker, so the
    // sanitised line is longer than the limit even though the input was cut to it first.
    let oversize = vec!["/a/b"; 200].join(" ");

    let sanitised = sanitise_notice_headline(&oversize);

    assert_eq!(sanitised, REDACTED_MARKER);
    assert!(!sanitised.contains("/a/b"), "no path survives: {sanitised}");
    assert_no_secret(&sanitised, "the headline");
}

/// A-02 and A-03: empty, single-token, many-token, multibyte and limit-sized headlines neither
/// panic nor produce a false positive, and sanitising twice changes nothing.
#[test]
fn a02_a03_headline_boundary_values_do_not_panic_or_flag_harmless_text() {
    let fill = |tail: &str| {
        format!(
            "{padding} {tail}",
            padding = "x".repeat(MAX_NOTICE_HEADLINE_BYTES - 1 - tail.len())
        )
    };
    let harmless = [
        String::new(),
        "   ".to_string(),
        "a".to_string(),
        "/".to_string(),
        "~".to_string(),
        "c:/".to_string(),
        "token".to_string(),
        "authorization_level=3".to_string(),
        "0".to_string(),
        "false".to_string(),
        "null".to_string(),
        fill("done"),
        fill("task-01a2"),
        fill("https://example.com:8443"),
        "x".repeat(4096),
        (0..64)
            .map(|index| format!("word{index}"))
            .collect::<Vec<_>>()
            .join(" "),
        "and/or 3/4 \u{4e2d}\u{6587} bearer".to_string(),
    ];

    for headline in &harmless {
        let once = sanitise_notice_headline(headline);
        assert_eq!(
            sanitise_notice_headline(&once),
            once,
            "sanitising must be idempotent for {headline:?}"
        );
        assert!(!once.contains(CREDENTIAL_MARKER), "{headline:?} -> {once}");
        assert!(
            find_secret(&once).is_none() && !once.contains(CANARY),
            "{headline:?} -> {once}"
        );
        assert!(once.len() <= MAX_NOTICE_HEADLINE_BYTES);
    }

    // Values that look like a credential but are not one stay readable.
    assert_eq!(sanitise_notice_headline("tokenizer=1"), "tokenizer=1");
    // An assignment with an empty value is redacted as well: the sanitiser does not guess
    // whether an empty value is a credential, which is the conservative direction.
    assert_eq!(sanitise_notice_headline("token="), CREDENTIAL_MARKER);
    assert_eq!(sanitise_notice_headline("0"), "0");
    assert_eq!(sanitise_notice_headline("false"), "false");
    assert_eq!(sanitise_notice_headline("null"), "null");
    assert_eq!(sanitise_notice_headline(""), "");
}

// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 19 watcher, configuration and production wiring acceptance tests (RFC 0229).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use octog::bootstrap::{Config, SignalSourceSettings, build_persistent, signal_sources_from_yaml};
use octog::contracts::errors::StorageError;
use octog::contracts::signals::{
    ExternalSignal, SignalCommit, SignalRepository, SignalSourceError, SignalSourceId,
    SignalSourceKind, SignalSourcePort, SourceCursor, SourcePoll, StoredSourceState,
};
use octog::runtime::signal_monitor::{
    SignalMonitor, SignalMonitorError, WatcherSource, WatcherTiming,
};
use tokio_util::sync::CancellationToken;

const DIGEST: &str = "0101010101010101010101010101010101010101010101010101010101010101";

#[derive(Default)]
struct MemoryRepository {
    states: Mutex<HashMap<String, StoredSourceState>>,
    signals: Mutex<Vec<ExternalSignal>>,
    commits: AtomicUsize,
    resets: AtomicUsize,
    full_scans: Mutex<Vec<bool>>,
}

#[async_trait]
impl SignalRepository for MemoryRepository {
    async fn load_state(
        &self,
        source_id: &SignalSourceId,
    ) -> Result<Option<StoredSourceState>, StorageError> {
        Ok(self
            .states
            .lock()
            .expect("states")
            .get(source_id.as_str())
            .cloned())
    }

    async fn commit_poll(
        &self,
        source_id: &SignalSourceId,
        signals: &[ExternalSignal],
        commit: &SignalCommit,
    ) -> Result<u64, StorageError> {
        commit
            .validate()
            .map_err(|error| StorageError::PreconditionFailed {
                reason: error.to_string(),
            })?;
        self.commits.fetch_add(1, Ordering::SeqCst);
        self.full_scans
            .lock()
            .expect("full scans")
            .push(commit.full_scan);
        let mut stored = self.signals.lock().expect("signals");
        let mut inserted = 0;
        for signal in signals {
            if !stored.iter().any(|existing| {
                existing.source_id == signal.source_id
                    && existing.key == signal.key
                    && existing.content_digest == signal.content_digest
            }) {
                stored.push(signal.clone());
                inserted += 1;
            }
        }
        drop(stored);
        self.states.lock().expect("states").insert(
            source_id.as_str().to_string(),
            StoredSourceState {
                kind: commit.kind,
                root: commit.root.clone(),
                cursor: commit.cursor.clone(),
                feed_url: commit.feed_url.clone(),
                body_digest: commit.body_digest,
                last_polled_at_millis: commit.last_polled_at_millis,
            },
        );
        Ok(inserted)
    }

    async fn reset_state(&self, source_id: &SignalSourceId) -> Result<(), StorageError> {
        self.resets.fetch_add(1, Ordering::SeqCst);
        self.states
            .lock()
            .expect("states")
            .remove(source_id.as_str());
        Ok(())
    }
}

#[derive(Default)]
struct BlockingCommitRepository {
    inner: MemoryRepository,
    started: AtomicUsize,
}

#[async_trait]
impl SignalRepository for BlockingCommitRepository {
    async fn load_state(
        &self,
        source_id: &SignalSourceId,
    ) -> Result<Option<StoredSourceState>, StorageError> {
        self.inner.load_state(source_id).await
    }

    async fn commit_poll(
        &self,
        source_id: &SignalSourceId,
        signals: &[ExternalSignal],
        commit: &SignalCommit,
    ) -> Result<u64, StorageError> {
        self.started.fetch_add(1, Ordering::SeqCst);
        std::future::pending::<()>().await;
        self.inner.commit_poll(source_id, signals, commit).await
    }

    async fn reset_state(&self, source_id: &SignalSourceId) -> Result<(), StorageError> {
        self.inner.reset_state(source_id).await
    }
}

enum Behavior {
    Ready(Mutex<VecDeque<Result<SourcePoll, SignalSourceError>>>),
    Slow(Duration),
    Pending,
    Fail,
}

struct RecordingSource {
    behavior: Behavior,
    cursors: Mutex<Vec<Option<SourceCursor>>>,
    active: AtomicUsize,
    max_active: AtomicUsize,
    polls: AtomicUsize,
}

impl RecordingSource {
    fn new(_id: &str, outcomes: Vec<Result<SourcePoll, SignalSourceError>>) -> Self {
        Self {
            behavior: Behavior::Ready(Mutex::new(outcomes.into())),
            cursors: Mutex::new(Vec::new()),
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            polls: AtomicUsize::new(0),
        }
    }

    fn unchanged(_id: &str, behavior: Behavior) -> Self {
        Self {
            behavior,
            cursors: Mutex::new(Vec::new()),
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            polls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl SignalSourcePort for RecordingSource {
    async fn poll(&self, cursor: Option<&SourceCursor>) -> Result<SourcePoll, SignalSourceError> {
        self.cursors.lock().expect("cursors").push(cursor.cloned());
        self.polls.fetch_add(1, Ordering::SeqCst);
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(active, Ordering::SeqCst);
        let result = match &self.behavior {
            Behavior::Ready(outcomes) => outcomes
                .lock()
                .expect("outcomes")
                .pop_front()
                .unwrap_or_else(|| Ok(unchanged())),
            Behavior::Slow(delay) => {
                tokio::time::sleep(*delay).await;
                Ok(unchanged())
            }
            Behavior::Pending => std::future::pending().await,
            Behavior::Fail => Err(SignalSourceError::Transport {
                reason: "injected failure".to_string(),
            }),
        };
        self.active.fetch_sub(1, Ordering::SeqCst);
        result
    }
}

fn unchanged() -> SourcePoll {
    SourcePoll::Unchanged {
        cursor: SourceCursor::default(),
        files: Vec::new(),
    }
}

fn changed(id: &str) -> SourcePoll {
    SourcePoll::Changed {
        cursor: SourceCursor {
            value: "manifest".to_string(),
            resume_after: None,
            validators: Default::default(),
        },
        entries: vec![signal(id), signal(id)],
        budget_exhausted: false,
        files: Vec::new(),
    }
}

fn feed_changed() -> SourcePoll {
    SourcePoll::Changed {
        cursor: SourceCursor {
            value: DIGEST.to_string(),
            resume_after: None,
            validators: octog::contracts::signals::ConditionalValidators {
                etag: Some("old-validator".to_string()),
                last_modified: None,
            },
        },
        entries: Vec::new(),
        budget_exhausted: false,
        files: Vec::new(),
    }
}

fn signal(id: &str) -> ExternalSignal {
    ExternalSignal {
        source_id: SignalSourceId::new(id).expect("id"),
        key: "entry".to_string(),
        content_digest: [1; 32],
        headline: "entry".to_string(),
        observed_at_millis: 100,
    }
}

fn directory_source(id: &str, root: &str, port: Arc<RecordingSource>) -> WatcherSource {
    WatcherSource::new(
        SignalSourceId::new(id).expect("id"),
        SignalSourceKind::Directory,
        Some(root.to_string()),
        None,
        port,
    )
    .expect("directory metadata")
}

fn feed_source(id: &str, url: &str, port: Arc<RecordingSource>) -> WatcherSource {
    WatcherSource::new(
        SignalSourceId::new(id).expect("id"),
        SignalSourceKind::Feed,
        None,
        Some(url.to_string()),
        port,
    )
    .expect("feed metadata")
}

fn watcher(sources: Vec<WatcherSource>, repository: Arc<MemoryRepository>) -> Arc<SignalMonitor> {
    Arc::new(
        SignalMonitor::new(
            sources,
            repository,
            WatcherTiming::new(Duration::from_secs(10)).expect("timing"),
            Arc::new(|| 1_700_000_000_000),
        )
        .expect("watcher"),
    )
}

async fn settle() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

#[test]
fn timing_defaults_to_five_minutes_and_rejects_below_ten_seconds() {
    assert_eq!(
        WatcherTiming::default().poll_interval,
        Duration::from_secs(300)
    );
    for interval in [Duration::ZERO, Duration::from_secs(9)] {
        assert!(matches!(
            WatcherTiming::new(interval),
            Err(SignalMonitorError::InvalidTiming { .. })
        ));
    }
    assert!(WatcherTiming::new(Duration::from_secs(10)).is_ok());
}

#[test]
fn strict_source_schema_rejects_bad_fields_without_leaking_values() {
    let secret = "https://user:password@private.example/secret";
    let cases = [
        ("signal_sources:\n  - id: BAD\n    kind: feed\n", "id"),
        (
            "signal_sources:\n  - id: docs\n    kind: feed\n",
            "feed_url",
        ),
        (
            "signal_sources:\n  - id: docs\n    kind: feed\n    feed_url: https://example.com\n    root: /secret\n",
            "root",
        ),
        (
            "signal_sources:\n  - id: docs\n    kind: feed\n    feed_url: https://example.com\n    unknown: 1\n",
            "unknown",
        ),
        (
            "signal_sources:\n  - id: docs\n    kind: directory\n    root: /secret\n    max_depth: 65\n",
            "max_depth",
        ),
        (
            "signal_sources:\n  - id: docs\n    kind: directory\n    root: /secret\n    max_depth: 016\n",
            "max_depth",
        ),
        (
            "signal_sources:\n  - id: docs\n    kind: directory\n    root: /secret\n    max_file_bytes: 0\n",
            "max_file_bytes",
        ),
    ];
    for (input, field) in cases {
        let error = signal_sources_from_yaml(input)
            .expect_err("invalid source")
            .to_string();
        assert!(error.contains(field), "{error}");
        assert!(!error.contains("/secret"), "{error}");
        assert!(!error.contains("BAD"), "{error}");
    }
    let duplicate = signal_sources_from_yaml(concat!(
        "signal_sources:\n",
        "  - id: docs\n    kind: feed\n    feed_url: https://example.com\n",
        "  - id: docs\n    kind: feed\n    feed_url: https://example.com\n",
    ))
    .expect_err("duplicate id");
    assert!(duplicate.to_string().contains("docs"), "{duplicate}");
    for malformed in [
        "signal_sources:\n  - max_body_bytes: true\n    id: docs\n    kind: feed\n    feed_url: https://example.com\n",
        "signal_sources:\n  - kind: feed\n    kind: directory\n    id: docs\n    feed_url: https://example.com\n",
        "signal_sources:\n  - id: docs\n    kind: feed\n    feed_url: https://example.com\n    kind: directory\n",
        "signal_sources:\n  - id: docs\n    kind: feed\n    feed_url: https://example.com\n    max_body_bytes: PRIVATE\n",
    ] {
        let error = signal_sources_from_yaml(malformed)
            .expect_err("deferred entry error")
            .to_string();
        assert!(error.contains("signal_sources[0]"), "{error}");
    }
    let echoed = signal_sources_from_yaml(
        "signal_sources:\n  - id: docs\n    kind: feed\n    feed_url: https://example.com\n    max_body_bytes: PRIVATE\n",
    )
    .expect_err("wrong type")
    .to_string();
    assert!(echoed.contains("max_body_bytes"), "{echoed}");
    assert!(!echoed.contains("PRIVATE"), "{echoed}");
    let malformed =
        format!("signal_sources:\n  - id: docs\n    kind: feed\n    feed_url: \"{secret}\"\n");
    let parsed = signal_sources_from_yaml(&malformed);
    assert!(
        parsed.is_ok(),
        "syntax parsing is independent of URL validation"
    );
}

#[tokio::test]
async fn invalid_startup_configuration_and_timing_fail_closed_without_values() {
    let directory = tempfile::TempDir::new().expect("tempdir");
    let secret = "https://user:password@private.example/secret";
    let config = Config::new(directory.path())
        .with_signal_sources(vec![
            SignalSourceSettings::feed("docs", secret).expect("plain settings"),
        ])
        .expect("source ids");
    let error = match build_persistent(&config).await {
        Err(error) => error.to_string(),
        Ok(_) => panic!("invalid feed URL must fail startup"),
    };
    assert!(
        error.contains("docs") && error.contains("feed_url"),
        "{error}"
    );
    assert!(
        !error.contains(secret) && !error.contains("password"),
        "{error}"
    );

    let config = Config::new(directory.path()).with_signal_poll_interval(Duration::ZERO);
    assert!(matches!(
        build_persistent(&config).await,
        Err(StorageError::InvalidConfiguration { .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn slow_source_never_overlaps_and_timer_starts_after_completion() {
    let port = Arc::new(RecordingSource::unchanged(
        "docs",
        Behavior::Slow(Duration::from_secs(30)),
    ));
    let watcher = watcher(
        vec![directory_source("docs", "/docs", port.clone())],
        Arc::new(MemoryRepository::default()),
    );
    let shutdown = CancellationToken::new();
    let runner = tokio::spawn(watcher.run(shutdown.clone()));
    settle().await;
    assert_eq!(port.polls.load(Ordering::SeqCst), 1);
    tokio::time::advance(Duration::from_secs(29)).await;
    settle().await;
    assert_eq!(port.polls.load(Ordering::SeqCst), 1);
    tokio::time::advance(Duration::from_secs(10)).await;
    settle().await;
    assert_eq!(port.polls.load(Ordering::SeqCst), 1);
    tokio::time::advance(Duration::from_secs(9)).await;
    settle().await;
    assert_eq!(port.polls.load(Ordering::SeqCst), 1);
    tokio::time::advance(Duration::from_secs(1)).await;
    settle().await;
    assert_eq!(port.polls.load(Ordering::SeqCst), 2);
    assert_eq!(port.max_active.load(Ordering::SeqCst), 1);
    shutdown.cancel();
    runner.await.expect("runner");
}

#[tokio::test(start_paused = true)]
async fn cancellation_during_idle_and_poll_exits_without_committing() {
    let repository = Arc::new(MemoryRepository::default());
    let idle = watcher(Vec::new(), repository.clone());
    idle.run(CancellationToken::new()).await;

    let port = Arc::new(RecordingSource::unchanged("docs", Behavior::Pending));
    let running = watcher(
        vec![directory_source("docs", "/docs", port)],
        repository.clone(),
    );
    let shutdown = CancellationToken::new();
    let runner = tokio::spawn(running.run(shutdown.clone()));
    settle().await;
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(1), runner)
        .await
        .expect("bounded cancellation")
        .expect("runner");
    assert_eq!(repository.commits.load(Ordering::SeqCst), 0);
    assert!(repository.signals.lock().expect("signals").is_empty());
}

#[tokio::test]
async fn cancellation_during_commit_discards_the_uncommitted_batch() {
    let repository = Arc::new(BlockingCommitRepository::default());
    let port = Arc::new(RecordingSource::new("docs", vec![Ok(changed("docs"))]));
    let watcher = Arc::new(
        SignalMonitor::new(
            vec![directory_source("docs", "/docs", port)],
            repository.clone(),
            WatcherTiming::new(Duration::from_secs(10)).expect("timing"),
            Arc::new(|| 100),
        )
        .expect("watcher"),
    );
    let shutdown = CancellationToken::new();
    let runner = tokio::spawn(watcher.run(shutdown.clone()));
    tokio::time::timeout(Duration::from_secs(1), async {
        while repository.started.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("repository commit did not start");
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(1), runner)
        .await
        .expect("bounded commit cancellation")
        .expect("runner");
    assert_eq!(repository.inner.commits.load(Ordering::SeqCst), 0);
    assert!(repository.inner.signals.lock().expect("signals").is_empty());
}

#[tokio::test(start_paused = true)]
async fn cancellation_while_a_source_is_idle_exits_promptly() {
    let port = Arc::new(RecordingSource::new("docs", vec![Ok(unchanged())]));
    let watcher = watcher(
        vec![directory_source("docs", "/docs", port.clone())],
        Arc::new(MemoryRepository::default()),
    );
    let shutdown = CancellationToken::new();
    let runner = tokio::spawn(watcher.run(shutdown.clone()));
    settle().await;
    assert_eq!(port.polls.load(Ordering::SeqCst), 1);
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(1), runner)
        .await
        .expect("idle cancellation")
        .expect("runner");
    assert_eq!(port.polls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn restart_resumes_cursor_and_duplicate_input_is_one_row() {
    let repository = Arc::new(MemoryRepository::default());
    let first = Arc::new(RecordingSource::new("docs", vec![Ok(changed("docs"))]));
    let watcher = watcher(Vec::new(), repository.clone());
    assert_eq!(
        watcher
            .poll_once(
                &directory_source("docs", "/docs", first),
                CancellationToken::new(),
            )
            .await
            .expect("first poll"),
        Some(1)
    );

    let restarted = Arc::new(RecordingSource::new("docs", vec![Ok(changed("docs"))]));
    assert_eq!(
        watcher
            .poll_once(
                &directory_source("docs", "/docs", restarted.clone()),
                CancellationToken::new(),
            )
            .await
            .expect("restart poll"),
        Some(0)
    );
    assert_eq!(
        restarted.cursors.lock().expect("cursors")[0]
            .as_ref()
            .expect("committed cursor")
            .value,
        "manifest"
    );
    assert_eq!(repository.signals.lock().expect("signals").len(), 1);
}

#[tokio::test]
async fn concurrent_polls_of_one_source_are_serialized() {
    let repository = Arc::new(MemoryRepository::default());
    let watcher = watcher(Vec::new(), repository);
    let port = Arc::new(RecordingSource::unchanged(
        "docs",
        Behavior::Slow(Duration::from_millis(50)),
    ));
    let source = directory_source("docs", "/docs", port.clone());
    let (first, second) = tokio::join!(
        watcher.poll_once(&source, CancellationToken::new()),
        watcher.poll_once(&source, CancellationToken::new()),
    );
    first.expect("first poll");
    second.expect("second poll");
    assert_eq!(port.polls.load(Ordering::SeqCst), 2);
    assert_eq!(port.max_active.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn poll_once_completes_while_the_source_runner_is_idle() {
    let port = Arc::new(RecordingSource::new("docs", vec![Ok(unchanged())]));
    let source = directory_source("docs", "/docs", port.clone());
    let watcher = watcher(
        vec![directory_source("docs", "/docs", port)],
        Arc::new(MemoryRepository::default()),
    );
    let shutdown = CancellationToken::new();
    let runner = tokio::spawn(watcher.clone().run(shutdown.clone()));
    settle().await;
    let inserted = tokio::time::timeout(
        Duration::from_secs(1),
        watcher.poll_once(&source, CancellationToken::new()),
    )
    .await
    .expect("manual poll must not wait for runner shutdown")
    .expect("manual poll");
    assert_eq!(inserted, Some(0));
    shutdown.cancel();
    runner.await.expect("runner");
}

#[tokio::test]
async fn full_scan_is_derived_from_the_input_cursor() {
    let repository = Arc::new(MemoryRepository::default());
    let watcher = watcher(Vec::new(), repository.clone());
    let mut first = changed("docs");
    if let SourcePoll::Changed { cursor, .. } = &mut first {
        cursor.resume_after = Some("a".to_string());
    }
    let first_port = Arc::new(RecordingSource::new("docs", vec![Ok(first)]));
    watcher
        .poll_once(
            &directory_source("docs", "/docs", first_port),
            CancellationToken::new(),
        )
        .await
        .expect("first leg");
    let continuation_port = Arc::new(RecordingSource::new("docs", vec![Ok(changed("docs"))]));
    watcher
        .poll_once(
            &directory_source("docs", "/docs", continuation_port),
            CancellationToken::new(),
        )
        .await
        .expect("continuation");
    assert_eq!(
        *repository.full_scans.lock().expect("full scans"),
        [true, false]
    );
}

#[tokio::test]
async fn root_kind_and_feed_url_changes_reset_only_polling_state() {
    let repository = Arc::new(MemoryRepository::default());
    let watcher = watcher(Vec::new(), repository.clone());
    let old = Arc::new(RecordingSource::new("docs", vec![Ok(changed("docs"))]));
    watcher
        .poll_once(
            &directory_source("docs", "/old", old),
            CancellationToken::new(),
        )
        .await
        .expect("old root");
    let moved = Arc::new(RecordingSource::new("docs", vec![Ok(changed("docs"))]));
    watcher
        .poll_once(
            &directory_source("docs", "/new", moved.clone()),
            CancellationToken::new(),
        )
        .await
        .expect("new root");
    assert_eq!(repository.resets.load(Ordering::SeqCst), 1);
    assert!(moved.cursors.lock().expect("cursors")[0].is_none());
    assert_eq!(repository.signals.lock().expect("signals").len(), 1);

    let feed = Arc::new(RecordingSource::new("docs", vec![Ok(feed_changed())]));
    watcher
        .poll_once(
            &feed_source("docs", "https://example.com/old", feed),
            CancellationToken::new(),
        )
        .await
        .expect("kind change");
    assert_eq!(repository.resets.load(Ordering::SeqCst), 2);
    let moved_feed = Arc::new(RecordingSource::new("docs", vec![Ok(feed_changed())]));
    watcher
        .poll_once(
            &feed_source("docs", "https://example.com/new", moved_feed.clone()),
            CancellationToken::new(),
        )
        .await
        .expect("URL change");
    assert_eq!(repository.resets.load(Ordering::SeqCst), 3);
    assert!(moved_feed.cursors.lock().expect("cursors")[0].is_none());
    let state = repository
        .load_state(&SignalSourceId::new("docs").expect("id"))
        .await
        .expect("load")
        .expect("state");
    assert_eq!(state.feed_url.as_deref(), Some("https://example.com/new"));
}

#[tokio::test(start_paused = true)]
async fn persistent_failure_retries_at_the_fixed_interval() {
    let port = Arc::new(RecordingSource::unchanged("docs", Behavior::Fail));
    let watcher = watcher(
        vec![directory_source("docs", "/docs", port.clone())],
        Arc::new(MemoryRepository::default()),
    );
    let shutdown = CancellationToken::new();
    let runner = tokio::spawn(watcher.run(shutdown.clone()));
    settle().await;
    assert_eq!(port.polls.load(Ordering::SeqCst), 1);
    tokio::time::advance(Duration::from_secs(10)).await;
    settle().await;
    assert_eq!(port.polls.load(Ordering::SeqCst), 2);
    tokio::time::advance(Duration::from_secs(10)).await;
    settle().await;
    assert_eq!(port.polls.load(Ordering::SeqCst), 3);
    shutdown.cancel();
    runner.await.expect("runner");
}

#[tokio::test]
async fn two_sources_observing_one_entry_create_two_rows() {
    let repository = Arc::new(MemoryRepository::default());
    let watcher = watcher(Vec::new(), repository.clone());
    for id in ["first", "second"] {
        let port = Arc::new(RecordingSource::new(id, vec![Ok(changed(id))]));
        watcher
            .poll_once(
                &directory_source(id, "/same", port),
                CancellationToken::new(),
            )
            .await
            .expect("poll");
    }
    assert_eq!(repository.signals.lock().expect("signals").len(), 2);
}

#[tokio::test]
async fn zero_sources_start_no_lifecycle_watcher_task() {
    let directory = tempfile::TempDir::new().expect("tempdir");
    let (mut composition, _publisher) = build_persistent(&Config::new(directory.path()))
        .await
        .expect("composition");
    assert!(composition.signal_monitor().is_none());
    let service = composition.service().expect("service");
    assert!(format!("{service:?}").contains("tasks: 2"));
}

#[cfg(unix)]
#[tokio::test]
async fn real_composition_persists_zero_cost_signals_without_runtime_side_effects() {
    let directory = tempfile::TempDir::new().expect("tempdir");
    let root = tempfile::TempDir::new().expect("root");
    std::fs::write(root.path().join("entry.txt"), "external change").expect("write input");
    let yaml = format!(
        "signal_sources:\n  - id: docs\n    kind: directory\n    root: '{}'\n",
        root.path().display()
    );
    let config = Config::new(directory.path())
        .with_signal_sources_yaml(&yaml)
        .expect("configuration");
    let (mut composition, _publisher) = build_persistent(&config)
        .await
        .expect("persistent composition");
    assert!(composition.signal_monitor().is_some());
    let service = composition.service().expect("service");
    assert!(format!("{service:?}").contains("tasks: 3"));
    let service = service
        .with_shutdown_timeout(Duration::from_secs(2))
        .expect("shutdown timeout");
    let shutdown = CancellationToken::new();
    let server =
        tokio::spawn(service.serve("127.0.0.1:0".parse().expect("bind"), shutdown.clone()));
    let pool = octog::adapters::storage::sqlite::open(&config.database_path())
        .await
        .expect("open database");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM external_signals")
            .fetch_one(&pool)
            .await
            .expect("count signals");
        if rows == 1 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "signal was not persisted"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    for table in ["sessions", "tasks", "operations", "outbox"] {
        let rows: i64 = match table {
            "sessions" => sqlx::query_scalar("SELECT COUNT(*) FROM sessions"),
            "tasks" => sqlx::query_scalar("SELECT COUNT(*) FROM tasks"),
            "operations" => sqlx::query_scalar("SELECT COUNT(*) FROM operations"),
            "outbox" => sqlx::query_scalar("SELECT COUNT(*) FROM outbox"),
            _ => unreachable!("fixed table list"),
        }
        .fetch_one(&pool)
        .await
        .expect("unchanged runtime table");
        assert_eq!(rows, 0, "{table} changed during signal polling");
    }
    let cost_classes: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT cost_class FROM external_signals")
            .fetch_all(&pool)
            .await
            .expect("token classes");
    assert_eq!(cost_classes, ["free"]);
    shutdown.cancel();
    server
        .await
        .expect("server task")
        .expect("graceful shutdown");
}

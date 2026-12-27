// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 21 Core core changes against a real temporary Git repository, the real SQLite
//! evolution ledger and the real approval runtime, with a fake gate runner (RFC 0268
//! section 9, Core rows). The real cargo gates are covered by one `#[ignore]`d test.

use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

mod common;

use async_trait::async_trait;
use octog::adapters::gates::cargo::CargoGateRunner;
use octog::adapters::skills::audit_repo::AuditRepo;
use octog::adapters::skills::store::LocalSkillFiles;
use octog::adapters::storage::sqlite::approvals::SqliteApprovalRepository;
use octog::adapters::storage::sqlite::evolution::SqliteEvolutionRepository;
use octog::adapters::storage::sqlite::ledger::{
    SqliteOperationLedger, SqliteStartupReconciliation, SqliteTaskLedger,
};
use octog::adapters::storage::sqlite::resource_locks::SqliteResourceLockRepository;
use octog::adapters::storage::sqlite::{migration_delta_after_second_run, open};
use octog::adapters::worktree::core::GitCoreWorktree;
use octog::adapters::worktree::git::GitWorktreeAdapter;
use octog::bootstrap::{Config, build_persistent, build_persistent_with_core_source};
use octog::contracts::errors::StorageError;
use octog::contracts::evolution::{
    EvolutionAuditEvent, EvolutionRepository, EvolutionRequest, EvolutionStatus, EvolutionTarget,
    EvolutionTier, RequestId,
};
use octog::contracts::evolution_core::{
    CoreGate, CoreWorktreeError, CoreWorktreePort, FORBIDDEN_CORE_PATHS, GateError, GateResult,
    GateRunner, PathPolicyVerdict, check_path_policy,
};
use octog::contracts::models::{AttemptId, OperationId, TaskId, TaskStatus};
use octog::contracts::ports::{
    OperationCompletion, OperationExecutionRequest, OperationRecord, OperationRepository,
    ResourceLeaseRequest, ResourceLockRepository, StartupReconciliation, TaskRepository,
    TaskTransition,
};
use octog::kernel::scoped_token::ScopedTokenManager;
use octog::runtime::evolution_core::{
    CleanupOutcome, CoreApprovalBinding, CoreOutcome, CorePipeline, CorePolicy, CorePolicyError,
    EvolutionCoreError,
};
use octog::runtime::evolution_skill::{SkillOutcome, SkillPipeline};
use sqlx::SqlitePool;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

/// The pipeline type the tests drive: the real Operation ledger behind a switch that makes
/// the next `begin_execution` fail.
type TestStack = CorePipeline<
    SqliteApprovalRepository,
    SqliteTaskLedger,
    SqliteResourceLockRepository,
    GitWorktreeAdapter,
    FailingOperations,
>;

#[derive(Clone)]
struct FailingOperations {
    inner: Arc<SqliteOperationLedger>,
    fail_begin_once: Arc<AtomicBool>,
}

#[async_trait]
impl OperationRepository for FailingOperations {
    async fn create(
        &self,
        operation: OperationRecord,
        idempotency_key: String,
    ) -> Result<(), StorageError> {
        self.inner.create(operation, idempotency_key).await
    }
    async fn claim(&self, operation_id: &OperationId) -> Result<(), StorageError> {
        self.inner.claim(operation_id).await
    }
    async fn complete(
        &self,
        operation_id: &OperationId,
        result_json: String,
        completed_at_millis: u64,
    ) -> Result<(), StorageError> {
        self.inner
            .complete(operation_id, result_json, completed_at_millis)
            .await
    }
    async fn find_by_idempotency_key(
        &self,
        idempotency_key: &str,
    ) -> Result<Option<OperationRecord>, StorageError> {
        self.inner.find_by_idempotency_key(idempotency_key).await
    }
    async fn begin_execution(
        &self,
        request: OperationExecutionRequest,
    ) -> Result<(), StorageError> {
        if self.fail_begin_once.swap(false, Ordering::SeqCst) {
            return Err(StorageError::Unavailable {
                reason: "injected begin_execution failure".to_string(),
            });
        }
        self.inner.begin_execution(request).await
    }
    async fn complete_execution(
        &self,
        completion: OperationCompletion,
    ) -> Result<(), StorageError> {
        self.inner.complete_execution(completion).await
    }
}

/// The pipeline type the composition root assembles.
type ComposedCore = CorePipeline<
    SqliteApprovalRepository,
    SqliteTaskLedger,
    SqliteResourceLockRepository,
    GitWorktreeAdapter,
    SqliteOperationLedger,
>;

const RUNTIME_PREFIX: &str = "src/runtime/";
const LOCK_KEY: &str = "evolution";

/// The Docker Sandbox limits every Core fixture uses.
fn default_tool_limits() -> common::settings::ToolLimits {
    common::settings::ToolLimits {
        cpu_count: 1.0,
        memory_bytes: 268_435_456,
        process_limit: 64,
        timeout_millis: 30_000,
    }
}

#[tokio::test]
async fn composition_assembles_core_only_when_evolution_is_configured() {
    let without = tempfile::tempdir().expect("data dir");
    let (composition, _publisher) = build_persistent(&Config::new(without.path()))
        .await
        .expect("composition without evolution boots");
    assert!(composition.evolution_skill().is_none());
    assert!(composition.evolution_tool().is_none());
    assert!(composition.evolution_core().is_none());
    assert!(composition.evolution_metrics().is_none());
    assert!(composition.evolution_repository().is_some());

    let with = tempfile::tempdir().expect("data dir");
    let yaml = common::settings::evolution_yaml(
        &"b".repeat(40),
        RUNTIME_PREFIX,
        Some(default_tool_limits()),
    );
    let config = Config::new(with.path())
        .with_signal_sources_yaml(&yaml)
        .expect("config");
    // The preflight accepts a primary checkout only; the workspace this binary was built
    // from may itself be a linked Worktree.
    let (_primary, source) = primary_checkout();
    let (composition, _publisher) = build_persistent_with_core_source(&config, Some(&source))
        .await
        .expect("composition with evolution boots");
    let pipeline: &Arc<ComposedCore> = composition
        .evolution_core()
        .expect("core pipeline is assembled with evolution");
    assert_eq!(pipeline.metrics().export(), "");
    assert!(composition.evolution_skill().is_some());
    assert!(composition.evolution_tool().is_some());
    assert!(composition.evolution_metrics().is_some());
    // The Worktree root is relative to the data directory, never the working directory.
    assert!(!Path::new("worktrees").exists());
}

#[tokio::test]
async fn composition_rejects_a_linked_checkout_before_touching_the_ledger() {
    let with = tempfile::tempdir().expect("data dir");
    let yaml = common::settings::evolution_yaml(
        &"b".repeat(40),
        RUNTIME_PREFIX,
        Some(default_tool_limits()),
    );
    let config = Config::new(with.path())
        .with_signal_sources_yaml(&yaml)
        .expect("config");
    let (_primary, source) = primary_checkout();
    let linked = tempfile::tempdir_in(std::env::temp_dir()).expect("linked tempdir");
    git(
        &source,
        &[
            "worktree",
            "add",
            "-q",
            linked.path().to_str().expect("utf-8 path"),
            "-b",
            "linked",
        ],
    );
    assert!(
        linked.path().join(".git").is_file(),
        "a linked checkout keeps a `.git` file"
    );
    let error = build_persistent_with_core_source(&config, Some(linked.path()))
        .await
        .err()
        .expect("a linked checkout must fail composition");
    let StorageError::InvalidConfiguration { reason } = &error else {
        panic!("{error:?}");
    };
    assert!(
        reason.contains("primary Git checkout") && reason.contains("linked worktrees"),
        "the reason names the layout: {reason}"
    );
    assert!(
        !reason.contains(linked.path().to_string_lossy().as_ref()),
        "the reason must not leak the absolute path: {reason}"
    );
}

/// A primary checkout (`.git` is a directory) with one commit, for the composition tests.
fn primary_checkout() -> (TempDir, PathBuf) {
    let source = tempfile::tempdir_in(std::env::temp_dir()).expect("source tempdir");
    let root = source.path().to_path_buf();
    git(&root, &["init", "-q", "-b", "main"]);
    write(&root.join("README.md"), b"base\n");
    git(&root, &["add", "--all"]);
    git(&root, &["commit", "-qm", "base", "--no-verify"]);
    (source, root)
}

#[tokio::test]
async fn composition_rejects_a_checkout_git_does_not_recognize_before_touching_the_ledger() {
    let with = tempfile::tempdir().expect("data dir");
    let yaml = common::settings::evolution_yaml(
        &"d".repeat(40),
        RUNTIME_PREFIX,
        Some(default_tool_limits()),
    );
    let config = Config::new(with.path())
        .with_signal_sources_yaml(&yaml)
        .expect("config");
    // An empty `.git` directory passes a plain directory check but is not a repository:
    // Git must be asked before migration or reconciliation can touch the ledger.
    let empty = tempfile::tempdir_in(std::env::temp_dir()).expect("empty tempdir");
    fs::create_dir(empty.path().join(".git")).expect(".git dir");
    let error = build_persistent_with_core_source(&config, Some(empty.path()))
        .await
        .err()
        .expect("an unusable checkout must fail composition");
    let StorageError::InvalidConfiguration { reason } = &error else {
        panic!("{error:?}");
    };
    assert!(
        reason.contains("primary Git checkout") && reason.contains("linked worktrees"),
        "the reason names the layout: {reason}"
    );
    assert!(
        !reason.contains(empty.path().to_string_lossy().as_ref()),
        "the reason must not leak the absolute path: {reason}"
    );
    assert!(
        !with.path().join("octog.db").exists(),
        "the ledger was never opened"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn composition_accepts_a_primary_checkout_whose_name_ends_in_a_space() {
    // `rev-parse --show-toplevel` prints the directory followed by a newline; only the
    // terminator may be removed, a trailing space is part of the name.
    let base = tempfile::tempdir_in(std::env::temp_dir()).expect("base tempdir");
    let root = base.path().join("workspace ");
    fs::create_dir(&root).expect("mkdir");
    git(&root, &["init", "-q", "-b", "main"]);
    write(&root.join("README.md"), b"base\n");
    git(&root, &["add", "--all"]);
    git(&root, &["commit", "-qm", "base", "--no-verify"]);
    let with = tempfile::tempdir().expect("data dir");
    let yaml = common::settings::evolution_yaml(
        &"e".repeat(40),
        RUNTIME_PREFIX,
        Some(default_tool_limits()),
    );
    let config = Config::new(with.path())
        .with_signal_sources_yaml(&yaml)
        .expect("config");
    let (composition, _publisher) = build_persistent_with_core_source(&config, Some(&root))
        .await
        .expect("a checkout directory with a trailing space boots");
    assert!(composition.evolution_core().is_some());
}

#[cfg(unix)]
#[tokio::test]
async fn composition_accepts_a_primary_checkout_whose_name_ends_in_a_carriage_return() {
    // Git terminates `rev-parse --show-toplevel` with LF alone on Linux; a directory
    // name that ends in a carriage return is therefore valid and the CR must survive.
    let base = tempfile::tempdir_in(std::env::temp_dir()).expect("base tempdir");
    let root = base.path().join("workspace\r");
    fs::create_dir(&root).expect("mkdir");
    git(&root, &["init", "-q", "-b", "main"]);
    write(&root.join("README.md"), b"base\n");
    git(&root, &["add", "--all"]);
    git(&root, &["commit", "-qm", "base", "--no-verify"]);
    let with = tempfile::tempdir().expect("data dir");
    let yaml = common::settings::evolution_yaml(
        &"f".repeat(40),
        RUNTIME_PREFIX,
        Some(default_tool_limits()),
    );
    let config = Config::new(with.path())
        .with_signal_sources_yaml(&yaml)
        .expect("config");
    let (composition, _publisher) = build_persistent_with_core_source(&config, Some(&root))
        .await
        .expect("a checkout directory with a trailing carriage return boots");
    assert!(composition.evolution_core().is_some());
}
#[tokio::test]
async fn composition_fails_fast_when_the_core_source_checkout_is_missing() {
    let with = tempfile::tempdir().expect("data dir");
    let yaml = common::settings::evolution_yaml(
        &"c".repeat(40),
        RUNTIME_PREFIX,
        Some(default_tool_limits()),
    );
    let config = Config::new(with.path())
        .with_signal_sources_yaml(&yaml)
        .expect("config");
    let missing = with.path().join("no-such-checkout");
    let error = build_persistent_with_core_source(&config, Some(&missing))
        .await
        .err()
        .expect("a missing source checkout must fail composition");
    let StorageError::InvalidConfiguration { reason } = &error else {
        panic!("{error:?}");
    };
    assert!(
        reason.contains("Git source checkout"),
        "the reason names the problem: {reason}"
    );
    assert!(
        !reason.contains(&missing.to_string_lossy().to_string()),
        "the reason must not leak the absolute path: {reason}"
    );
    // The preflight runs before the ledger is opened: nothing was migrated or
    // reconciled, so no persisted Task or approval could have been changed.
    assert!(
        !config.database_path().exists(),
        "the database must not be created before the checkout is validated"
    );
    // Without `evolution` the Core source is never consulted.
    let without = tempfile::tempdir().expect("data dir");
    build_persistent_with_core_source(&Config::new(without.path()), Some(&missing))
        .await
        .expect("no evolution, no source check");
}

/// Source-level isolation: the Git Core Worktree adapter and the cargo gate runner are each
/// constructed exactly once, inside the `evolution` guard of the composition root, and
/// `main.rs` never touches the Core pipeline.
#[test]
fn composition_keeps_core_constructions_inside_the_evolution_guard() {
    fn rust_files(directory: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(directory).expect("read src directory") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                rust_files(&path, out);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                out.push(path);
            }
        }
    }
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    assert!(files.len() > 10, "the scan must cover the whole crate");

    let spelled = ["GitCoreWorktree::new(", "CargoGateRunner::default()"];
    let mut sites: Vec<(String, &str, usize, Vec<String>)> = Vec::new();
    for file in &files {
        let text = fs::read_to_string(file).expect("read source");
        if file.ends_with("main.rs") {
            assert!(
                !text.contains("evolution_core"),
                "main.rs must not touch Core"
            );
        }
        let production = text.split("#[cfg(test)]").next().unwrap_or_default();
        assert!(
            !production.contains("CargoGateRunner::with_program"),
            "{} pins a gate program in production code",
            file.display()
        );
        for (index, line) in production.lines().enumerate() {
            for spelling in spelled {
                if line.contains(spelling) {
                    sites.push((
                        file.display().to_string(),
                        spelling,
                        index,
                        production.lines().map(str::to_string).collect(),
                    ));
                }
            }
        }
    }
    assert_eq!(sites.len(), 2, "one assembly point per adapter: {sites:?}");
    for (file, spelling, index, lines) in &sites {
        assert!(
            file.ends_with("bootstrap\\composition_root.rs")
                || file.ends_with("bootstrap/composition_root.rs"),
            "{spelling} must be assembled in the composition root: {file}"
        );
        let mut guarded = false;
        // Core is assembled as one statement, `let evolution_core = config` … `.transpose()?;`;
        // the construction must sit inside that statement.
        let statement_start = lines[..*index]
            .iter()
            .rposition(|line| line.trim_start().starts_with("let evolution_core = config"));
        let statement_end = lines[*index..]
            .iter()
            .position(|line| line.trim() == ".transpose()?;")
            .map(|offset| *index + offset);
        let evolution_guarded = statement_start.is_some_and(|start| {
            lines[start..*index]
                .iter()
                .any(|line| line.trim() == ".evolution()")
        });
        if evolution_guarded && statement_end.is_some() {
            guarded = true;
        }
        assert!(
            guarded,
            "{spelling} must be built inside the `evolution` guard"
        );
    }
}

struct TestClock {
    now: Mutex<i64>,
}

impl TestClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            now: Mutex::new(1_000),
        })
    }

    fn advance(&self, millis: i64) {
        *self.now.lock().expect("clock") += millis;
    }

    fn closure(self: &Arc<Self>) -> octog::runtime::evolution_skill::Clock {
        let clock = self.clone();
        Arc::new(move || *clock.now.lock().expect("clock"))
    }
}

type GatePlan = Result<GateResult, GateError>;

type GateHook = Box<dyn Fn(CoreGate, &Path) + Send>;

/// Records every gate it is asked to run and replays a scripted outcome per call.
struct FakeGates {
    ran: Mutex<Vec<CoreGate>>,
    plan: Mutex<VecDeque<GatePlan>>,
    on_run: Mutex<Option<GateHook>>,
}

impl FakeGates {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ran: Mutex::new(Vec::new()),
            plan: Mutex::new(VecDeque::new()),
            on_run: Mutex::new(None),
        })
    }

    /// Scripts the next outcomes: `passes` passes, then `tail`.
    fn script(&self, passes: usize, tail: Vec<GatePlan>) {
        let mut plan = VecDeque::new();
        plan.extend((0..passes).map(|_| Ok(GateResult::Passed)));
        plan.extend(tail);
        *self.plan.lock().expect("plan") = plan;
    }

    fn ran(&self) -> Vec<CoreGate> {
        self.ran.lock().expect("ran").clone()
    }

    fn reset_ran(&self) {
        self.ran.lock().expect("ran").clear();
    }

    fn on_run(&self, hook: impl Fn(CoreGate, &Path) + Send + 'static) {
        *self.on_run.lock().expect("hook") = Some(Box::new(hook));
    }
}

#[async_trait]
impl GateRunner for FakeGates {
    async fn run(
        &self,
        gate: CoreGate,
        worktree: &Path,
        _timeout_millis: u64,
        _cancellation: CancellationToken,
    ) -> Result<GateResult, GateError> {
        self.ran.lock().expect("ran").push(gate);
        if let Some(hook) = self.on_run.lock().expect("hook").as_ref() {
            hook(gate, worktree);
        }
        self.plan
            .lock()
            .expect("plan")
            .pop_front()
            .unwrap_or(Ok(GateResult::Passed))
    }
}

type PortFactory = Box<dyn Fn(&Path, &Path) -> Arc<dyn CoreWorktreePort>>;

fn real_port() -> PortFactory {
    Box::new(|source, root| Arc::new(GitCoreWorktree::new(source, root)))
}

/// Delegates to the real adapter and optionally moves `HEAD` where the pipeline must notice.
struct DriftingWorktree {
    inner: GitCoreWorktree,
    drift_after_create: bool,
    commit_before_patch: bool,
    commit_fails: bool,
    fixed_digest: bool,
    dirty_after_commit: bool,
    hide_gitfile_after_parent: bool,
    resolve_error: bool,
}

/// A port whose content digest never changes, so the per-gate comparison cannot be the
/// control under test.
fn fixed_digest_port() -> PortFactory {
    Box::new(move |source, root| {
        Arc::new(DriftingWorktree {
            inner: GitCoreWorktree::new(source, root),
            drift_after_create: false,
            commit_before_patch: false,
            commit_fails: false,
            fixed_digest: true,
            dirty_after_commit: false,
            resolve_error: false,
            hide_gitfile_after_parent: false,
        })
    })
}

fn drifting_port(
    drift_after_create: bool,
    commit_before_patch: bool,
    commit_fails: bool,
) -> PortFactory {
    Box::new(move |source, root| {
        Arc::new(DriftingWorktree {
            inner: GitCoreWorktree::new(source, root),
            drift_after_create,
            commit_before_patch,
            commit_fails,
            fixed_digest: false,
            dirty_after_commit: false,
            resolve_error: false,
            hide_gitfile_after_parent: false,
        })
    })
}

/// A port whose `resolve` fails like a transient Git error on every call.
fn resolve_error_port() -> PortFactory {
    Box::new(move |source, root| {
        Arc::new(DriftingWorktree {
            inner: GitCoreWorktree::new(source, root),
            drift_after_create: false,
            commit_before_patch: false,
            commit_fails: false,
            fixed_digest: false,
            dirty_after_commit: false,
            resolve_error: true,
            hide_gitfile_after_parent: false,
        })
    })
}

/// A port that leaves an uncommitted file behind after `commit_all`.
fn late_edit_port() -> PortFactory {
    Box::new(move |source, root| {
        Arc::new(DriftingWorktree {
            inner: GitCoreWorktree::new(source, root),
            drift_after_create: false,
            commit_before_patch: false,
            commit_fails: false,
            fixed_digest: false,
            dirty_after_commit: true,
            resolve_error: false,
            hide_gitfile_after_parent: false,
        })
    })
}

/// A port that removes the Worktree's `.git` file after `commit_all`, so the snapshot
/// snapshot capture cannot read it.
fn hidden_gitfile_port() -> PortFactory {
    Box::new(move |source, root| {
        Arc::new(DriftingWorktree {
            inner: GitCoreWorktree::new(source, root),
            drift_after_create: false,
            commit_before_patch: false,
            commit_fails: false,
            fixed_digest: false,
            dirty_after_commit: false,
            hide_gitfile_after_parent: true,
            resolve_error: false,
        })
    })
}
impl CoreWorktreePort for DriftingWorktree {
    fn create(&self, request_id: &str, stable_commit: &str) -> Result<PathBuf, CoreWorktreeError> {
        let path = self.inner.create(request_id, stable_commit)?;
        if self.drift_after_create {
            git(
                &path,
                &["commit", "--allow-empty", "-qm", "drift", "--no-verify"],
            );
        }
        Ok(path)
    }
    fn resolve(&self, request_id: &str) -> Result<PathBuf, CoreWorktreeError> {
        if self.resolve_error {
            return Err(CoreWorktreeError::Git("worktree list"));
        }
        self.inner.resolve(request_id)
    }
    fn head(&self, worktree: &Path) -> Result<String, CoreWorktreeError> {
        self.inner.head(worktree)
    }
    fn apply_patch(&self, worktree: &Path, patch: &[u8]) -> Result<(), CoreWorktreeError> {
        self.inner.apply_patch(worktree, patch)
    }
    fn changed_paths(&self, worktree: &Path) -> Result<Vec<String>, CoreWorktreeError> {
        self.inner.changed_paths(worktree)
    }
    fn discard_changes(&self, worktree: &Path) -> Result<(), CoreWorktreeError> {
        self.inner.discard_changes(worktree)
    }
    fn commit_all(&self, worktree: &Path, request_id: &str) -> Result<String, CoreWorktreeError> {
        if self.commit_fails {
            return Err(CoreWorktreeError::Git("commit"));
        }
        if self.commit_before_patch {
            // The patch commit ends up one commit above the stable commit.
            git(
                worktree,
                &[
                    "commit",
                    "--allow-empty",
                    "-qm",
                    "in between",
                    "--no-verify",
                ],
            );
        }
        let commit = self.inner.commit_all(worktree, request_id)?;
        if self.dirty_after_commit {
            // An edit that lands after the commit and before the snapshot capture.
            write(&worktree.join("docs/sneaky.md"), b"uncommitted\n");
        }
        Ok(commit)
    }
    fn first_parent(
        &self,
        worktree: &Path,
        commit: &str,
    ) -> Result<Option<String>, CoreWorktreeError> {
        let parent = self.inner.first_parent(worktree, commit)?;
        if self.hide_gitfile_after_parent {
            // The Worktree becomes unreadable after the parent check and before the
            // snapshot capture.
            fs::remove_file(worktree.join(".git")).expect("remove the gitfile");
        }
        Ok(parent)
    }
    fn has_uncommitted_changes(&self, worktree: &Path) -> Result<bool, CoreWorktreeError> {
        self.inner.has_uncommitted_changes(worktree)
    }
    fn content_digest(&self, worktree: &Path) -> Result<String, CoreWorktreeError> {
        if self.fixed_digest {
            return Ok("fixed".to_string());
        }
        self.inner.content_digest(worktree)
    }
    fn has_ignored_files(&self, worktree: &Path) -> Result<bool, CoreWorktreeError> {
        self.inner.has_ignored_files(worktree)
    }
    fn remove(&self, worktree: &Path, request_id: &str) -> Result<(), CoreWorktreeError> {
        self.inner.remove(worktree, request_id)
    }
    fn remove_branch(&self, request_id: &str) -> Result<bool, CoreWorktreeError> {
        self.inner.remove_branch(request_id)
    }
}

struct Harness {
    _source: TempDir,
    _data: TempDir,
    source: PathBuf,
    data_dir: PathBuf,
    pool: SqlitePool,
    evolution: Arc<SqliteEvolutionRepository>,
    pipeline: TestStack,
    operations: Arc<FailingOperations>,
    stable_commit: String,
    clock: Arc<TestClock>,
    gates: Arc<FakeGates>,
    binding: CoreApprovalBinding,
}

async fn new_harness(port: PortFactory, allowed_paths: Vec<String>) -> Harness {
    new_harness_with(port, allowed_paths, 604_800_000).await
}

async fn new_harness_with(
    port: PortFactory,
    allowed_paths: Vec<String>,
    retention_millis: u64,
) -> Harness {
    let source = tempfile::tempdir_in(std::env::temp_dir()).expect("source tempdir");
    let data = tempfile::tempdir_in(std::env::temp_dir()).expect("data tempdir");
    let source_dir = source.path().to_path_buf();
    let data_dir = data.path().to_path_buf();
    git(&source_dir, &["init", "-q", "-b", "main"]);
    write(&source_dir.join("src/runtime/mod.rs"), b"base\n");
    write(&source_dir.join("docs/guide.md"), b"guide\n");
    git(&source_dir, &["add", "--all"]);
    git(
        &source_dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "base",
            "--no-verify",
        ],
    );
    let stable_commit = git(&source_dir, &["rev-parse", "HEAD"]).trim().to_string();

    let pool = open(&data_dir.join("octog.db")).await.expect("open");
    migration_delta_after_second_run(&pool)
        .await
        .expect("migrate");
    seed_running_task(&pool, "task", "attempt", "session").await;
    seed_running_task(&pool, "other", "attempt-other", "session").await;

    let evolution = Arc::new(SqliteEvolutionRepository::new(pool.clone()));
    let clock = TestClock::new();
    let gates = FakeGates::new();
    let state = GitWorktreeAdapter::new(source_dir.clone(), data_dir.join("worktrees"));
    let operations = Arc::new(FailingOperations {
        inner: Arc::new(SqliteOperationLedger::new(pool.clone())),
        fail_begin_once: Arc::new(AtomicBool::new(false)),
    });
    let pipeline = CorePipeline::new(
        evolution.clone(),
        port(&source_dir, &data_dir.join("worktrees")),
        gates.clone(),
        CorePolicy::new(allowed_paths, 1_800_000, retention_millis).expect("policy"),
        vec![LOCK_KEY.to_string()],
        SqliteApprovalRepository::new(pool.clone()),
        SqliteTaskLedger::new(pool.clone()),
        SqliteResourceLockRepository::new(pool.clone()),
        state,
        (*operations).clone(),
        Arc::new(Mutex::new(ScopedTokenManager::new())),
        clock.closure(),
    );
    Harness {
        _source: source,
        _data: data,
        source: source_dir,
        data_dir,
        pool,
        evolution,
        pipeline,
        operations,
        stable_commit,
        clock,
        gates,
        binding: CoreApprovalBinding {
            task_id: TaskId::new("task"),
            attempt_id: AttemptId::new("attempt"),
            session_id: "session".to_string(),
        },
    }
}

async fn seed_running_task(pool: &SqlitePool, task: &str, attempt: &str, session: &str) {
    sqlx::query("INSERT OR IGNORE INTO sessions (id, created_at) VALUES (?, 1)")
        .bind(session)
        .execute(pool)
        .await
        .expect("seed session");
    sqlx::query("INSERT INTO tasks (id, status, updated_at) VALUES (?, 'running', 1)")
        .bind(task)
        .execute(pool)
        .await
        .expect("seed task");
    sqlx::query(
        "INSERT INTO attempts (id, task_id, session_id, reason, started_at) \
         VALUES (?, ?, ?, 'initial', 1)",
    )
    .bind(attempt)
    .bind(task)
    .bind(session)
    .execute(pool)
    .await
    .expect("seed attempt");
}

fn core_request(id: &str, stable_commit: &str, paths: &[&str]) -> EvolutionRequest {
    EvolutionRequest {
        request_id: RequestId::new(id),
        tier: EvolutionTier::Core,
        target: EvolutionTarget::CorePatch {
            paths: paths.iter().map(|path| (*path).to_string()).collect(),
        },
        stable_commit: Some(stable_commit.to_string()),
        authorization_ref: "test-authority".to_string(),
        created_at_millis: 1,
    }
}

fn skill_request(id: &str) -> EvolutionRequest {
    EvolutionRequest {
        request_id: RequestId::new(id),
        tier: EvolutionTier::Skill,
        target: EvolutionTarget::Skill {
            slug: "../escape".to_string(),
            relative_path: "SKILL.md".to_string(),
            content_sha256: "a".repeat(64),
        },
        stable_commit: None,
        authorization_ref: "test-authority".to_string(),
        created_at_millis: 1,
    }
}

/// Adds one file under the Runtime source prefix.
fn patch_adding(path: &str) -> Vec<u8> {
    format!(
        "diff --git a/{path} b/{path}\nnew file mode 100644\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,1 @@\n+pub fn extra() {{}}\n"
    )
    .into_bytes()
}

async fn create(harness: &Harness, request: EvolutionRequest) {
    harness.evolution.create(request).await.expect("create");
}

async fn run(harness: &Harness, id: &str, patch: &[u8]) -> CoreOutcome {
    harness
        .pipeline
        .run(
            &RequestId::new(id),
            patch,
            &harness.binding,
            &CancellationToken::new(),
        )
        .await
        .expect("run")
}

async fn decide(
    harness: &Harness,
    id: &str,
    granted: bool,
) -> Result<CoreOutcome, EvolutionCoreError> {
    harness
        .pipeline
        .decide(
            &RequestId::new(id),
            &harness.binding,
            granted,
            "reviewer",
            &CancellationToken::new(),
        )
        .await
}

/// Acts as the scheduler on the granted Task: re-acquires the configured resource and
/// commits `Queued -> Running`. `Err` carries the lock error when another Task holds the
/// resource, as in production.
async fn scheduler_resumes(harness: &Harness) -> Result<(), String> {
    static RESUMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let resume = RESUMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    SqliteResourceLockRepository::new(harness.pool.clone())
        .acquire_all(ResourceLeaseRequest {
            task_id: TaskId::new("task"),
            attempt_id: harness.binding.attempt_id.clone(),
            keys: vec![LOCK_KEY.to_string()],
            now_millis: 9_880_000,
            expires_at_millis: 10_000_000,
        })
        .await
        .map_err(|error| error.to_string())?;
    SqliteTaskLedger::new(harness.pool.clone())
        .commit_transition(TaskTransition {
            task_id: TaskId::new("task"),
            from: TaskStatus::Queued,
            to: TaskStatus::Running,
            event_kind: "scheduled".to_string(),
            event_payload: "{}".to_string(),
            outbox_event_id: format!("scheduled-task-{resume}"),
            outbox_topic: "task.lifecycle".to_string(),
            timestamp_millis: 1_000,
        })
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

async fn status(harness: &Harness, id: &str) -> EvolutionStatus {
    harness
        .evolution
        .get(&RequestId::new(id))
        .await
        .expect("record")
        .status
}

async fn audit(harness: &Harness, id: &str) -> Vec<EvolutionAuditEvent> {
    harness
        .evolution
        .list_audit(&RequestId::new(id))
        .await
        .expect("audit")
}

async fn task_status(harness: &Harness, task: &str) -> String {
    sqlx::query_scalar::<_, String>("SELECT status FROM tasks WHERE id = ?")
        .bind(task)
        .fetch_one(&harness.pool)
        .await
        .expect("task status")
}

async fn approval_status(harness: &Harness, id: &str) -> String {
    sqlx::query_scalar::<_, String>("SELECT status FROM approvals WHERE id = ?")
        .bind(format!("evolution-{id}"))
        .fetch_one(&harness.pool)
        .await
        .expect("approval")
}

/// `None` when no ticket exists, otherwise whether it was consumed.
async fn ticket_consumed(harness: &Harness, id: &str) -> Option<bool> {
    sqlx::query_scalar::<_, Option<i64>>("SELECT consumed_at FROM sandbox_tickets WHERE id = ?")
        .bind(format!("evolution-{id}"))
        .fetch_optional(&harness.pool)
        .await
        .expect("ticket")
        .map(|consumed_at| consumed_at.is_some())
}

async fn held_locks(harness: &Harness, task: &str) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM resource_locks WHERE owner_task_id = ?")
        .bind(task)
        .fetch_one(&harness.pool)
        .await
        .expect("locks")
}

fn worktree_path(harness: &Harness, id: &str) -> PathBuf {
    harness.data_dir.join("worktrees").join(id)
}

fn git(root: &Path, arguments: &[&str]) -> String {
    // A private empty config: a fixed name in the shared temp directory can be left
    // unwritable by another user and break fixture setup before Git starts.
    let empty_config = tempfile::NamedTempFile::new().expect("empty git config");
    let mut all = vec![
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "-c",
        "commit.gpgsign=false",
    ];
    all.extend_from_slice(arguments);
    // Same isolation as the production adapter (`worktree::git::git_command`): the
    // environment is cleared so an inherited `GIT_DIR` / `GIT_WORK_TREE` /
    // `GIT_INDEX_FILE` can never point a fixture command at the caller's repository.
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(&all)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", empty_config.path())
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("git");
    assert!(
        output.status.success(),
        "git {all:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn write(path: &Path, content: &[u8]) {
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, content).expect("write");
}

fn branch_exists(source: &Path, id: &str) -> bool {
    // A private empty config: a fixed name in the shared temp directory can be left
    // unwritable by another user and break fixture setup before Git starts.
    let empty_config = tempfile::NamedTempFile::new().expect("empty git config");
    Command::new("git")
        .arg("-C")
        .arg(source)
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/evolution/{id}"),
        ])
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", empty_config.path())
        .env("GIT_TERMINAL_PROMPT", "0")
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

async fn applied(harness: &Harness, id: &str) -> String {
    create(harness, core_request(id, &harness.stable_commit, &[])).await;
    let outcome = run(
        harness,
        id,
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await;
    let CoreOutcome::AwaitingApproval { commit, .. } = outcome else {
        panic!("expected AwaitingApproval, got {outcome:?}");
    };
    let outcome = decide(harness, id, true).await.expect("decide");
    assert!(
        matches!(outcome, CoreOutcome::ResumePending { .. }),
        "{outcome:?}"
    );
    assert_eq!(task_status(harness, "task").await, "queued");
    scheduler_resumes(harness).await.expect("schedule");
    let outcome = decide(harness, id, true).await.expect("resumed decide");
    assert!(
        matches!(outcome, CoreOutcome::Applied { .. }),
        "{outcome:?}"
    );
    commit
}

fn tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    fn walk(root: &Path, dir: &Path, files: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(dir).expect("read_dir") {
            let entry = entry.expect("entry");
            let path = entry.path();
            let name = path
                .strip_prefix(root)
                .expect("strip")
                .to_string_lossy()
                .replace('\\', "/");
            if path.is_dir() {
                walk(root, &path, files);
            } else {
                files.insert(name, fs::read(&path).expect("read"));
            }
        }
    }
    walk(root, root, &mut files);
    files
}

/// Source checkout state the pipeline must leave alone, plus the paths Git may add.
#[derive(Debug)]
struct SourceState {
    head: String,
    index: Vec<u8>,
    work_tree: BTreeMap<String, Vec<u8>>,
    refs: Vec<String>,
    git_files: BTreeMap<String, Vec<u8>>,
}

fn source_state(source: &Path) -> SourceState {
    let dot_git = source.join(".git");
    let git_files = tree(&dot_git)
        .into_iter()
        .filter(|(name, _)| {
            // RFC 0268 section 4: Git may add the evolution ref, its reflog, the
            // allocated `.git/worktrees/<name>` entry and the commit's own objects (the
            // object store is shared by every Worktree; new objects are additive and
            // immutable). `packed-refs` is only Git's packed representation of the refs,
            // whose values are compared separately; nothing else may change.
            !name.starts_with("worktrees/")
                && name != "packed-refs"
                && !name.starts_with("objects/")
                && !name.starts_with("refs/heads/evolution/")
                && !name.starts_with("logs/refs/heads/evolution/")
        })
        .collect();
    let refs = git(
        source,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    )
    .lines()
    .filter(|reference| !reference.starts_with("refs/heads/evolution/"))
    .map(str::to_string)
    .collect();
    let work_tree = tree(source)
        .into_iter()
        .filter(|(name, _)| name != ".git" && !name.starts_with(".git/"))
        .collect();
    SourceState {
        head: fs::read_to_string(dot_git.join("HEAD")).expect("HEAD"),
        index: fs::read(dot_git.join("index")).expect("index"),
        work_tree,
        refs,
        git_files,
    }
}

fn changed_keys(
    before: &BTreeMap<String, Vec<u8>>,
    after: &BTreeMap<String, Vec<u8>>,
) -> Vec<String> {
    before
        .keys()
        .chain(after.keys())
        .filter(|key| before.get(*key) != after.get(*key))
        .map(|key| (*key).clone())
        .collect()
}

#[tokio::test]
async fn core_rejects_forbidden_path_before_running_gates() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request(
            "forbidden",
            &harness.stable_commit,
            &[&format!("{RUNTIME_PREFIX}extra.rs"), "docs/guide.md"],
        ),
    )
    .await;
    let outcome = run(
        &harness,
        "forbidden",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await;
    assert_eq!(
        outcome,
        CoreOutcome::Rejected {
            reason: "path not allowed: docs/guide.md".to_string()
        }
    );
    assert_eq!(
        status(&harness, "forbidden").await,
        EvolutionStatus::Rejected
    );
    assert!(harness.gates.ran().is_empty(), "gates must not run");
    assert!(
        matches!(
            audit(&harness, "forbidden").await.last(),
            Some(EvolutionAuditEvent::ValidationFinished {
                gate: Some(gate),
                passed: false,
                detail: Some(detail),
            }) if gate == "core_patch" && detail == "path not allowed: docs/guide.md"
        ),
        "audit must name the path policy"
    );
    // The patch was discarded so the retention cleanup can remove the Worktree later.
    let path = worktree_path(&harness, "forbidden");
    assert!(path.exists());
    assert_eq!(git(&path, &["status", "--porcelain=v1"]), "");
}

#[tokio::test]
async fn core_rejects_supervisor_paths_even_if_configured() {
    for forbidden in FORBIDDEN_CORE_PATHS {
        let policy = CorePolicy::new(
            vec![format!("{forbidden}/src/"), RUNTIME_PREFIX.to_string()],
            1,
            1,
        );
        assert_eq!(
            policy,
            Err(CorePolicyError::ForbiddenPrefix(0)),
            "{forbidden}"
        );
        assert_eq!(
            check_path_policy(
                &format!("{forbidden}/src/lib.rs"),
                &[RUNTIME_PREFIX.to_string()]
            ),
            PathPolicyVerdict::Forbidden,
            "{forbidden}"
        );
    }
    assert_eq!(
        check_path_policy(
            "crates\\Octog-Supervisor\\src\\lib.rs",
            &["crates/".to_string()]
        ),
        PathPolicyVerdict::Forbidden
    );
    assert_eq!(
        check_path_policy("tools/archcheck/tests/fixtures/v61_phase22/expected", &[]),
        PathPolicyVerdict::Forbidden
    );
    assert_eq!(
        check_path_policy("tools/archcheck/tests/fixtures/v54_x/expected", &[]),
        PathPolicyVerdict::NotAllowed
    );
    // Component-aware: a sibling crate that only shares the name prefix is not forbidden.
    assert_eq!(
        check_path_policy(
            "crates/octog-supervisor-tools/src/lib.rs",
            &["crates/".to_string()]
        ),
        PathPolicyVerdict::Allowed
    );
    assert_eq!(
        check_path_policy("../outside", &["../".to_string()]),
        PathPolicyVerdict::Malformed
    );
    assert_eq!(
        check_path_policy(".git/config", &[".git/".to_string()]),
        PathPolicyVerdict::Malformed
    );

    // A configuration that stops short of the Supervisor paths is accepted, and a patch that
    // reaches them is still refused.
    let harness = new_harness(
        real_port(),
        vec![
            "docs/".to_string(),
            "tools/archcheck/tests/fixtures/v4".to_string(),
        ],
    )
    .await;
    for (id, path) in [
        ("supervisor", "crates/octog-supervisor/src/lib.rs"),
        (
            "fixture",
            "tools/archcheck/tests/fixtures/v60_phase21/expected",
        ),
    ] {
        create(&harness, core_request(id, &harness.stable_commit, &[path])).await;
        let outcome = run(&harness, id, &patch_adding(path)).await;
        assert_eq!(
            outcome,
            CoreOutcome::Rejected {
                reason: format!("supervisor path: {path}")
            },
            "{id}"
        );
    }
    assert!(harness.gates.ran().is_empty());
}

#[tokio::test]
async fn core_gate_failure_rejected_without_requesting_approval() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    let gates = CoreGate::ALL;
    for (index, gate) in gates.into_iter().enumerate() {
        let id = format!("gate-{index}");
        harness.gates.reset_ran();
        create(&harness, core_request(&id, &harness.stable_commit, &[])).await;
        harness.gates.script(index, vec![Ok(GateResult::Failed)]);
        let outcome = run(
            &harness,
            &id,
            &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
        )
        .await;
        assert_eq!(
            outcome,
            CoreOutcome::Rejected {
                reason: "gate failed".to_string()
            },
            "{gate}"
        );
        let events = audit(&harness, &id).await;
        assert!(
            matches!(
                events.last(),
                Some(EvolutionAuditEvent::ValidationFinished {
                    gate: Some(name),
                    passed: false,
                    detail: Some(_),
                }) if name == gate.name()
            ),
            "{gate}: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, EvolutionAuditEvent::AwaitingApproval { .. })),
            "{gate}: approval must not be requested"
        );
        let approvals: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM approvals")
            .fetch_one(&harness.pool)
            .await
            .expect("approvals");
        assert_eq!(approvals, 0, "{gate}");
        assert_eq!(harness.gates.ran(), gates[..=index].to_vec(), "{gate}");
        assert_eq!(
            git(&worktree_path(&harness, &id), &["status", "--porcelain=v1"]),
            ""
        );
    }
}

#[tokio::test]
async fn core_rejects_a_gate_that_smuggles_a_forbidden_path() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("post-gate", &harness.stable_commit, &[]),
    )
    .await;
    harness.gates.on_run(|gate: CoreGate, worktree: &Path| {
        if gate == CoreGate::Archcheck {
            // The patch's own code runs with the Worktree writable.
            write(
                &worktree.join("crates/octog-supervisor/src/lib.rs"),
                b"smuggled\n",
            );
            write(&worktree.join("docs/extra.md"), b"smuggled\n");
        }
    });
    let outcome = run(
        &harness,
        "post-gate",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await;
    assert_eq!(
        outcome,
        CoreOutcome::Rejected {
            // The per-gate digest sees the smuggled file first; the post-gate path policy
            // stays as a second control for a change that keeps the digest equal.
            reason: "worktree changed during gate archcheck".to_string()
        }
    );
    assert_eq!(harness.gates.ran(), CoreGate::ALL.to_vec());
    assert!(matches!(
        audit(&harness, "post-gate").await.last(),
        Some(EvolutionAuditEvent::ValidationFinished {
            gate: Some(gate),
            passed: false,
            detail: Some(detail),
        }) if gate == "archcheck" && detail == "worktree changed during gate archcheck"
    ));
    // Nothing was committed: the branch still points at the stable commit, the patch is
    // discarded.
    assert_eq!(
        git(
            &harness.source,
            &["rev-parse", "refs/heads/evolution/post-gate"]
        )
        .trim(),
        harness.stable_commit
    );
    let worktree = worktree_path(&harness, "post-gate");
    assert_eq!(
        git(&worktree, &["rev-parse", "HEAD"]).trim(),
        harness.stable_commit
    );
    assert_eq!(git(&worktree, &["status", "--porcelain=v1"]), "");
    assert!(!worktree.join("docs/extra.md").exists());
    let approvals: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM approvals")
        .fetch_one(&harness.pool)
        .await
        .expect("approvals");
    assert_eq!(approvals, 0);
}

async fn decided_rows(harness: &Harness, id: &str) -> usize {
    audit(harness, id)
        .await
        .iter()
        .filter(|event| matches!(event, EvolutionAuditEvent::HumanDecided { .. }))
        .count()
}

#[tokio::test]
async fn core_decide_resumes_from_validating_after_the_decision_was_recorded() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("resume", &harness.stable_commit, &[]),
    )
    .await;
    let CoreOutcome::AwaitingApproval { commit, .. } = run(
        &harness,
        "resume",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await
    else {
        panic!("expected AwaitingApproval");
    };
    assert!(matches!(
        decide(&harness, "resume", true).await.expect("grant"),
        CoreOutcome::ResumePending { .. }
    ));
    // The decision is durable with the grant: the request sits in `Validating` with one
    // `HumanDecided` row naming the approved commit until the scheduler re-runs the Task.
    assert_eq!(decided_rows(&harness, "resume").await, 1);
    assert!(matches!(
        audit(&harness, "resume").await.last(),
        Some(EvolutionAuditEvent::HumanDecided {
            granted: true,
            commit: Some(decided),
            ..
        }) if decided == &commit
    ));
    assert_eq!(
        status(&harness, "resume").await,
        EvolutionStatus::Validating
    );
    scheduler_resumes(&harness).await.expect("schedule");
    assert_eq!(
        decide(&harness, "resume", true)
            .await
            .expect("resume from validating"),
        CoreOutcome::Applied { commit }
    );
    let events = audit(&harness, "resume").await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, EvolutionAuditEvent::HumanDecided { .. }))
            .count(),
        1,
        "the decision is recorded exactly once: {events:?}"
    );
    assert_eq!(status(&harness, "resume").await, EvolutionStatus::Applied);
    assert_eq!(task_status(&harness, "task").await, "completed");
}

#[tokio::test]
async fn core_escalation_refuses_a_request_still_validating_before_writing() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    harness
        .evolution
        .create(skill_request("busy"))
        .await
        .expect("create");
    sqlx::query("UPDATE evolution_requests SET status = 'Validating' WHERE request_id = 'busy'")
        .execute(&harness.pool)
        .await
        .expect("force validating");
    let before = audit(&harness, "busy").await.len();
    let patch = patch_adding(&format!("{RUNTIME_PREFIX}extra.rs"));
    assert!(matches!(
        harness
            .pipeline
            .escalate_to_core(
                &RequestId::new("busy"),
                harness.stable_commit.clone(),
                "auth-2".to_string(),
                &patch,
                &harness.binding,
                &CancellationToken::new(),
            )
            .await,
        Err(EvolutionCoreError::Storage(StorageError::PreconditionFailed { reason }))
            if reason == "a request in status Validating cannot be escalated"
    ));
    let record = harness
        .evolution
        .get(&RequestId::new("busy"))
        .await
        .expect("record");
    assert_eq!(record.status, EvolutionStatus::Validating);
    assert_eq!(record.request.tier, EvolutionTier::Skill);
    assert_eq!(record.request.authorization_ref, "test-authority");
    assert_eq!(audit(&harness, "busy").await.len(), before);
    assert!(!worktree_path(&harness, "busy").exists());
}

#[tokio::test]
async fn core_ticket_failure_after_applied_takes_the_task_off_running() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("ticket", &harness.stable_commit, &[]),
    )
    .await;
    run(
        &harness,
        "ticket",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await;
    assert!(matches!(
        decide(&harness, "ticket", true).await.expect("grant"),
        CoreOutcome::ResumePending { .. }
    ));
    scheduler_resumes(&harness).await.expect("schedule");
    assert_eq!(held_locks(&harness, "task").await, 1);
    // The one-shot ticket is bound to the Session of the approval; a binding with another
    // Session is refused before `Applied` depends on it: the request stays `Validating`,
    // the Task stays `Running` with its locks and the approval stays `approved`.
    let other_session = CoreApprovalBinding {
        session_id: "other-session".to_string(),
        ..harness.binding.clone()
    };
    assert!(matches!(
        harness
            .pipeline
            .decide(
                &RequestId::new("ticket"),
                &other_session,
                true,
                "reviewer",
                &CancellationToken::new(),
            )
            .await,
        Err(EvolutionCoreError::SessionMismatch)
    ));
    assert_eq!(
        status(&harness, "ticket").await,
        EvolutionStatus::Validating
    );
    assert_eq!(approval_status(&harness, "ticket").await, "approved");
    assert_eq!(task_status(&harness, "task").await, "running");
    assert_eq!(held_locks(&harness, "task").await, 1, "locks kept");
    assert!(
        !audit(&harness, "ticket")
            .await
            .iter()
            .any(|event| matches!(event, EvolutionAuditEvent::Applied { .. }))
    );
    // A ticket-step failure after `Applied`: the fused `begin_execution` transaction fails
    // (injected). `Applied` and the approval stay as recorded, the request is complete and
    // only the ticket step is missing; the Task must not stay `Running` with its locks.
    harness
        .operations
        .fail_begin_once
        .store(true, Ordering::SeqCst);
    assert!(
        harness
            .pipeline
            .decide(
                &RequestId::new("ticket"),
                &harness.binding,
                true,
                "reviewer",
                &CancellationToken::new(),
            )
            .await
            .is_err()
    );
    assert_eq!(status(&harness, "ticket").await, EvolutionStatus::Applied);
    assert_eq!(approval_status(&harness, "ticket").await, "approved");
    assert_eq!(
        task_status(&harness, "task").await,
        "needs_human_check",
        "the Task must not stay Running without an owner"
    );
    assert_eq!(held_locks(&harness, "task").await, 0, "locks released");
    let task_events: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM task_events WHERE task_id = 'task' AND kind = 'evolution_applied_ticket_failed'",
    )
    .fetch_one(&harness.pool)
    .await
    .expect("task events");
    assert_eq!(task_events, 1);
    // The scheduler is the only one that moves the Task back onto `Running`.
    assert!(matches!(
        decide(&harness, "ticket", true).await,
        Err(EvolutionCoreError::TaskNotRunning { .. })
    ));
}

#[tokio::test]
async fn core_counters_record_gate_failures_and_terminal_requests_without_content() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    assert_eq!(harness.pipeline.metrics().export(), "");
    create(
        &harness,
        core_request("counted", &harness.stable_commit, &[]),
    )
    .await;
    harness.gates.script(0, vec![Ok(GateResult::Failed)]);
    run(
        &harness,
        "counted",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await;
    assert_eq!(
        harness.pipeline.metrics().export(),
        "evolution_requests_total{tier=\"core\",status=\"rejected\"} 1\n\
         evolution_gate_failures_total{gate=\"fmt\"} 1"
    );
    harness.gates.script(
        1,
        vec![Err(GateError::Timeout {
            gate: CoreGate::Clippy,
        })],
    );
    create(&harness, core_request("timed", &harness.stable_commit, &[])).await;
    run(
        &harness,
        "timed",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await;
    let exported = harness.pipeline.metrics().export();
    assert!(
        exported.contains("evolution_gate_failures_total{gate=\"clippy\"} 1"),
        "{exported}"
    );
    assert!(
        exported.contains("evolution_requests_total{tier=\"core\",status=\"rejected\"} 2"),
        "{exported}"
    );
    assert_eq!(exported.lines().count(), 3, "{exported}");
    // Labels only: no request id, path or reason ever reaches the export.
    for forbidden in ["counted", "timed", "extra.rs", "gate failed", "timed out"] {
        assert!(
            !exported.contains(forbidden),
            "{exported} leaks {forbidden}"
        );
    }
}

#[tokio::test]
async fn core_human_rejection_preserves_worktree_and_never_merges() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    let before = source_state(&harness.source);
    create(
        &harness,
        core_request("reject", &harness.stable_commit, &[]),
    )
    .await;
    let outcome = run(
        &harness,
        "reject",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await;
    let CoreOutcome::AwaitingApproval {
        commit, worktree, ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(
        decide(&harness, "reject", false).await.expect("decide"),
        CoreOutcome::Rejected {
            reason: "rejected by human".to_string()
        }
    );
    assert_eq!(status(&harness, "reject").await, EvolutionStatus::Rejected);
    assert!(matches!(
        audit(&harness, "reject").await.last(),
        Some(EvolutionAuditEvent::HumanDecided {
            granted: false,
            approver,
            ..
        }) if approver == "reviewer"
    ));
    assert_eq!(approval_status(&harness, "reject").await, "denied");
    assert_eq!(task_status(&harness, "task").await, "needs_human_check");
    // Preserved for inspection: the Worktree exists at the rejected commit, nothing merged.
    assert!(worktree.exists());
    assert_eq!(git(&worktree, &["rev-parse", "HEAD"]).trim(), commit);
    assert_eq!(git(&worktree, &["status", "--porcelain=v1"]), "");
    assert!(branch_exists(&harness.source, "reject"));
    let after = source_state(&harness.source);
    assert_eq!(after.head, before.head);
    assert_eq!(after.refs, before.refs);
    assert_eq!(after.index, before.index);
    assert_eq!(
        git(&harness.source, &["rev-parse", "HEAD"]).trim(),
        harness.stable_commit
    );
}

#[tokio::test]
async fn core_has_no_runtime_path_to_merge_default_branch() {
    let sources = [
        include_str!("../src/runtime/evolution_core.rs"),
        include_str!("../src/adapters/worktree/core.rs"),
    ];
    for source in sources {
        for (number, line) in source.lines().enumerate() {
            let code = line.split("//").next().unwrap_or_default();
            // Git subcommands reach the adapter only as string literals.
            for verb in [
                "\"merge\"",
                "\"push\"",
                "\"pull\"",
                "\"rebase\"",
                "\"checkout\"",
            ] {
                assert!(
                    !code.contains(verb),
                    "line {} mentions {verb}: {line}",
                    number + 1
                );
            }
        }
    }
}

#[tokio::test]
async fn skill_tool_failure_never_escalates_tier() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    // Skill: the real Skill pipeline refuses the request; the tier never changes.
    let files = Arc::new(
        LocalSkillFiles::new(
            harness.data_dir.join("skills"),
            AuditRepo::new(&harness.data_dir, &harness.data_dir.join("evolution-audit"))
                .expect("audit repo"),
        )
        .expect("skill files"),
    );
    let skill = SkillPipeline::new(harness.evolution.clone(), files);
    harness
        .evolution
        .create(skill_request("skill"))
        .await
        .expect("create");
    let outcome = skill
        .apply(
            &RequestId::new("skill"),
            b"content",
            &CancellationToken::new(),
        )
        .await
        .expect("skill apply");
    assert!(
        matches!(outcome, SkillOutcome::Rejected { .. }),
        "{outcome:?}"
    );
    // Tool: the Core pipeline refuses the request without touching it.
    harness
        .evolution
        .create(EvolutionRequest {
            request_id: RequestId::new("tool"),
            tier: EvolutionTier::Tool,
            target: EvolutionTarget::Tool {
                directory: "tools/demo".to_string(),
                entry_point: "run.py".to_string(),
            },
            stable_commit: None,
            authorization_ref: "test-authority".to_string(),
            created_at_millis: 1,
        })
        .await
        .expect("create tool");
    assert!(matches!(
        harness
            .pipeline
            .run(
                &RequestId::new("tool"),
                b"",
                &harness.binding,
                &CancellationToken::new()
            )
            .await,
        Err(EvolutionCoreError::NotCoreRequest)
    ));
    for (id, tier) in [
        ("skill", EvolutionTier::Skill),
        ("tool", EvolutionTier::Tool),
    ] {
        let record = harness
            .evolution
            .get(&RequestId::new(id))
            .await
            .expect("record");
        assert_eq!(record.request.tier, tier, "{id}");
        assert!(
            matches!(
                record.status,
                EvolutionStatus::Rejected | EvolutionStatus::Requested
            ),
            "{id}: {:?}",
            record.status
        );
        assert!(
            !audit(&harness, id)
                .await
                .iter()
                .any(|event| matches!(event, EvolutionAuditEvent::TierEscalated { .. })),
            "{id}"
        );
    }
    // A finished request cannot change tier either.
    let error = harness
        .evolution
        .change_tier(
            &RequestId::new("skill"),
            EvolutionTier::Core,
            EvolutionTarget::CorePatch { paths: Vec::new() },
            Some(harness.stable_commit.clone()),
            "new-authority".to_string(),
            EvolutionStatus::Rejected,
            false,
            5,
        )
        .await
        .expect_err("terminal tier change");
    assert!(
        matches!(error, StorageError::PreconditionFailed { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn tier_change_requires_new_authorization_and_is_audited() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    harness
        .evolution
        .create(skill_request("tier"))
        .await
        .expect("create");
    let id = RequestId::new("tier");
    let before = audit(&harness, "tier").await.len();
    let patch = patch_adding(&format!("{RUNTIME_PREFIX}extra.rs"));
    let cancel = CancellationToken::new();
    // No patch: refused before any ledger write.
    assert!(matches!(
        harness
            .pipeline
            .escalate_to_core(
                &id,
                harness.stable_commit.clone(),
                "auth-2".to_string(),
                b"",
                &harness.binding,
                &cancel,
            )
            .await,
        Err(EvolutionCoreError::Storage(StorageError::PreconditionFailed { reason }))
            if reason == "escalation to Core requires a patch"
    ));
    for (commit, authorization) in [
        ("abc".to_string(), "auth-2".to_string()),
        (harness.stable_commit.clone(), "  ".to_string()),
        (harness.stable_commit.clone(), "test-authority".to_string()),
    ] {
        assert!(
            matches!(
                harness
                    .pipeline
                    .escalate_to_core(
                        &id,
                        commit,
                        authorization,
                        &patch,
                        &harness.binding,
                        &cancel,
                    )
                    .await,
                Err(EvolutionCoreError::Storage(
                    StorageError::PreconditionFailed { .. }
                ))
            ),
            "refused escalation"
        );
    }
    assert_eq!(
        audit(&harness, "tier").await.len(),
        before,
        "nothing audited on refusal"
    );
    assert_eq!(
        harness
            .evolution
            .get(&id)
            .await
            .expect("record")
            .request
            .tier,
        EvolutionTier::Skill,
        "nothing written on refusal"
    );
    let outcome = harness
        .pipeline
        .escalate_to_core(
            &id,
            harness.stable_commit.clone(),
            "auth-2".to_string(),
            &patch,
            &harness.binding,
            &cancel,
        )
        .await
        .expect("escalate");
    assert!(matches!(
        audit(&harness, "tier").await.iter().find(|event| matches!(
            event,
            EvolutionAuditEvent::TierEscalated { .. }
        )),
        Some(EvolutionAuditEvent::TierEscalated {
            from: EvolutionTier::Skill,
            to: EvolutionTier::Core,
            authorization_ref
        }) if authorization_ref == "auth-2"
    ));
    let record = harness.evolution.get(&id).await.expect("record");
    assert_eq!(record.request.tier, EvolutionTier::Core);
    assert_eq!(record.request.authorization_ref, "auth-2");
    assert_eq!(
        record.request.stable_commit.as_deref(),
        Some(harness.stable_commit.as_str())
    );
    assert_eq!(record.status, EvolutionStatus::AwaitingApproval);
    // The escalation ran the Core pipeline: a real approval bound to a gated commit.
    let CoreOutcome::AwaitingApproval {
        approval_id,
        commit,
        ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(approval_id, "evolution-tier");
    assert_eq!(
        audit(&harness, "tier")
            .await
            .iter()
            .filter(|event| matches!(event, EvolutionAuditEvent::AwaitingApproval { .. }))
            .count(),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT status FROM approvals WHERE id = ?")
            .bind(&approval_id)
            .fetch_one(&harness.pool)
            .await
            .expect("approval"),
        "requested"
    );
    assert_eq!(
        git(&worktree_path(&harness, "tier"), &["rev-parse", "HEAD"]).trim(),
        commit
    );
    assert_eq!(harness.gates.ran().len(), CoreGate::ALL.len());
    // De-escalation is not exposed by this pipeline; a Core request is refused as such.
    harness
        .evolution
        .create(core_request("already", &harness.stable_commit, &[]))
        .await
        .expect("create core");
    assert!(matches!(
        harness
            .pipeline
            .escalate_to_core(
                &RequestId::new("already"),
                harness.stable_commit.clone(),
                "auth-9".to_string(),
                &patch,
                &harness.binding,
                &cancel,
            )
            .await,
        Err(EvolutionCoreError::TierChangeRefused {
            current: EvolutionTier::Core
        })
    ));
}

#[tokio::test]
async fn evolution_never_writes_user_source_checkout() {
    let harness = new_harness_with(real_port(), vec![RUNTIME_PREFIX.to_string()], 1_000).await;
    let before = source_state(&harness.source);
    let commit = applied(&harness, "source").await;
    let during = source_state(&harness.source);
    assert_eq!(during.head, before.head);
    assert_eq!(during.index, before.index);
    assert_eq!(during.work_tree, before.work_tree);
    assert_eq!(during.refs, before.refs);
    assert!(
        changed_keys(&before.git_files, &during.git_files).is_empty(),
        "source .git changed: {:?}",
        changed_keys(&before.git_files, &during.git_files)
    );
    let all_refs = git(&harness.source, &["for-each-ref", "--format=%(refname)"]);
    let added_refs = all_refs
        .lines()
        .filter(|reference| reference.starts_with("refs/heads/evolution/"))
        .collect::<Vec<_>>();
    assert_eq!(added_refs, vec!["refs/heads/evolution/source"]);
    assert_eq!(
        git(
            &harness.source,
            &["rev-parse", "refs/heads/evolution/source"]
        )
        .trim(),
        commit
    );
    assert!(
        harness
            .source
            .join(".git/logs/refs/heads/evolution/source")
            .is_file()
    );
    assert!(harness.source.join(".git/worktrees/source").is_dir());
    assert_eq!(
        git(&harness.source, &["rev-parse", "HEAD"]).trim(),
        harness.stable_commit
    );

    // Retention, then cleanup restores the source `.git` exactly.
    assert_eq!(
        harness
            .pipeline
            .cleanup(&RequestId::new("source"))
            .await
            .expect("cleanup"),
        CleanupOutcome::Retained {
            reason: "retention window not elapsed".to_string()
        }
    );
    harness.clock.advance(1_000);
    assert_eq!(
        harness
            .pipeline
            .cleanup(&RequestId::new("source"))
            .await
            .expect("cleanup"),
        CleanupOutcome::Removed
    );
    assert!(!worktree_path(&harness, "source").exists());
    assert!(!branch_exists(&harness.source, "source"));
    let after = source_state(&harness.source);
    assert_eq!(after.head, before.head);
    assert_eq!(after.index, before.index);
    assert_eq!(after.work_tree, before.work_tree);
    assert_eq!(after.refs, before.refs);
    assert!(
        changed_keys(&before.git_files, &after.git_files).is_empty(),
        "source .git changed: {:?}",
        changed_keys(&before.git_files, &after.git_files)
    );
    assert_eq!(
        fs::read_dir(harness.source.join(".git/worktrees"))
            .map(|entries| entries.count())
            .unwrap_or(0),
        0
    );
    assert!(
        !harness
            .source
            .join(".git/logs/refs/heads/evolution/source")
            .exists()
    );
    assert_eq!(
        harness
            .pipeline
            .cleanup(&RequestId::new("source"))
            .await
            .expect("cleanup"),
        CleanupOutcome::Absent
    );
}

#[tokio::test]
async fn core_stable_commit_mismatch_needs_human_check() {
    // HEAD moved after creation: caught before anything is applied.
    let harness = new_harness(
        drifting_port(true, false, false),
        vec![RUNTIME_PREFIX.to_string()],
    )
    .await;
    create(&harness, core_request("drift", &harness.stable_commit, &[])).await;
    assert_eq!(
        run(
            &harness,
            "drift",
            &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
        )
        .await,
        CoreOutcome::NeedsHumanCheck {
            reason: "worktree head is not the stable commit".to_string()
        }
    );
    assert!(harness.gates.ran().is_empty());
    assert!(worktree_path(&harness, "drift").exists(), "preserved");
    assert!(branch_exists(&harness.source, "drift"));

    // The patch commit is not a child of the stable commit: caught before approval.
    let harness = new_harness(
        drifting_port(false, true, false),
        vec![RUNTIME_PREFIX.to_string()],
    )
    .await;
    create(
        &harness,
        core_request("parent", &harness.stable_commit, &[]),
    )
    .await;
    assert_eq!(
        run(
            &harness,
            "parent",
            &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
        )
        .await,
        CoreOutcome::NeedsHumanCheck {
            reason: "patch commit is not on the stable commit".to_string()
        }
    );
    assert_eq!(harness.gates.ran(), CoreGate::ALL.to_vec());
    assert!(
        !audit(&harness, "parent")
            .await
            .iter()
            .any(|event| matches!(event, EvolutionAuditEvent::AwaitingApproval { .. }))
    );
}

#[tokio::test]
async fn core_approval_with_matching_snapshot_and_ticket_applies_without_merging() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    let commit = applied(&harness, "apply").await;
    assert_eq!(status(&harness, "apply").await, EvolutionStatus::Applied);
    assert_eq!(
        task_status(&harness, "task").await,
        "completed",
        "the bound Task does not stay Running without an owner"
    );
    assert!(matches!(
        audit(&harness, "apply").await.last(),
        Some(EvolutionAuditEvent::Applied { digest_or_commit })
            if digest_or_commit == commit.as_str()
    ));
    assert!(audit(&harness, "apply").await.iter().any(|event| matches!(
        event,
        EvolutionAuditEvent::HumanDecided {
            granted: true,
            approver,
            ..
        } if approver == "reviewer"
    )));
    assert_eq!(approval_status(&harness, "apply").await, "consumed");
    assert_eq!(ticket_consumed(&harness, "apply").await, Some(true));
    // Idempotent: the resumed Turn may be retried after `Applied`.
    let applied_rows = audit(&harness, "apply")
        .await
        .iter()
        .filter(|event| matches!(event, EvolutionAuditEvent::Applied { .. }))
        .count();
    assert_eq!(applied_rows, 1);
    assert_eq!(
        decide(&harness, "apply", true)
            .await
            .expect("second decide"),
        CoreOutcome::Applied {
            commit: commit.clone()
        }
    );
    assert_eq!(
        audit(&harness, "apply")
            .await
            .iter()
            .filter(|event| matches!(event, EvolutionAuditEvent::Applied { .. }))
            .count(),
        1,
        "one Applied audit row after a repeated decide"
    );
    assert_eq!(status(&harness, "apply").await, EvolutionStatus::Applied);
    let operation: (String, String) =
        sqlx::query_as("SELECT status, tool_name FROM operations WHERE id = ?")
            .bind("evolution-apply")
            .fetch_one(&harness.pool)
            .await
            .expect("operation");
    assert_eq!(
        operation,
        ("Succeeded".to_string(), "evolution_core_apply".to_string())
    );
    assert_eq!(
        held_locks(&harness, "task").await,
        0,
        "locks released after apply"
    );
    let worktree = worktree_path(&harness, "apply");
    assert_eq!(git(&worktree, &["rev-parse", "HEAD"]).trim(), commit);
    assert_eq!(
        git(&worktree, &["rev-list", "--parents", "-n", "1", "HEAD"])
            .split_whitespace()
            .nth(1),
        Some(harness.stable_commit.as_str())
    );
    assert_eq!(
        git(&worktree, &["status", "--porcelain=v1"]),
        "",
        "clean after the commit"
    );
    assert_eq!(
        git(&harness.source, &["rev-parse", "HEAD"]).trim(),
        harness.stable_commit
    );
    assert_eq!(
        git(&harness.source, &["for-each-ref", "--format=%(refname)"]),
        "refs/heads/evolution/apply\nrefs/heads/main\n"
    );
}

#[tokio::test]
async fn core_worktree_directory_already_existing_is_rejected_without_creating_anything() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    let existing = worktree_path(&harness, "existing");
    write(&existing.join("keep.txt"), b"keep");
    create(
        &harness,
        core_request("existing", &harness.stable_commit, &[]),
    )
    .await;
    assert_eq!(
        run(
            &harness,
            "existing",
            &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
        )
        .await,
        CoreOutcome::Rejected {
            reason: "worktree directory already exists".to_string()
        }
    );
    assert!(!branch_exists(&harness.source, "existing"));
    assert_eq!(fs::read(existing.join("keep.txt")).expect("kept"), b"keep");
    assert!(harness.gates.ran().is_empty());
}

#[tokio::test]
async fn core_rejected_patch_leaves_the_worktree_untouched() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(&harness, core_request("patch", &harness.stable_commit, &[])).await;
    // A patch Git refuses is the patch's fault, not an infrastructure failure: the
    // request is `Rejected` naming the gate, as for any other refused input.
    assert_eq!(
        run(&harness, "patch", b"not a patch at all\n").await,
        CoreOutcome::Rejected {
            reason: "patch does not apply".to_string()
        }
    );
    assert!(matches!(
        audit(&harness, "patch").await.last(),
        Some(EvolutionAuditEvent::ValidationFinished {
            gate: Some(gate),
            passed: false,
            detail: Some(reason),
        }) if gate == "core_patch" && reason == "patch does not apply"
    ));
    let worktree = worktree_path(&harness, "patch");
    assert_eq!(
        git(&worktree, &["rev-parse", "HEAD"]).trim(),
        harness.stable_commit
    );
    assert_eq!(git(&worktree, &["status", "--porcelain=v1"]), "");
    assert!(harness.gates.ran().is_empty());
}

#[tokio::test]
async fn core_commit_failure_records_commit_failed() {
    let harness = new_harness(
        drifting_port(false, false, true),
        vec![RUNTIME_PREFIX.to_string()],
    )
    .await;
    create(
        &harness,
        core_request("commit", &harness.stable_commit, &[]),
    )
    .await;
    assert_eq!(
        run(
            &harness,
            "commit",
            &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
        )
        .await,
        CoreOutcome::Failed {
            reason: "commit_failed".to_string()
        }
    );
    assert!(matches!(
        audit(&harness, "commit").await.last(),
        Some(EvolutionAuditEvent::ValidationFinished {
            gate: Some(gate),
            passed: false,
            detail: Some(detail),
        }) if gate == "core_commit" && detail == "commit_failed"
    ));
    assert_eq!(status(&harness, "commit").await, EvolutionStatus::Failed);
    assert_eq!(harness.gates.ran(), CoreGate::ALL.to_vec());
}

#[tokio::test]
async fn core_gate_timeout_and_cancellation() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("timeout", &harness.stable_commit, &[]),
    )
    .await;
    harness.gates.script(
        1,
        vec![Err(GateError::Timeout {
            gate: CoreGate::Clippy,
        })],
    );
    assert_eq!(
        run(
            &harness,
            "timeout",
            &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
        )
        .await,
        CoreOutcome::Rejected {
            reason: "gate timed out".to_string()
        }
    );
    assert!(matches!(
        audit(&harness, "timeout").await.last(),
        Some(EvolutionAuditEvent::ValidationFinished {
            gate: Some(gate),
            passed: false,
            detail: Some(detail),
        }) if gate == "clippy" && detail == "gate timed out"
    ));
    assert_eq!(
        git(
            &worktree_path(&harness, "timeout"),
            &["status", "--porcelain=v1"]
        ),
        ""
    );

    // Cancelled while a gate runs.
    create(
        &harness,
        core_request("cancel", &harness.stable_commit, &[]),
    )
    .await;
    let cancellation = CancellationToken::new();
    let trigger = cancellation.clone();
    harness.gates.on_run(move |gate, _| {
        if gate == CoreGate::Test {
            trigger.cancel()
        }
    });
    harness.gates.script(
        2,
        vec![Err(GateError::Cancelled {
            gate: CoreGate::Test,
        })],
    );
    assert_eq!(
        harness
            .pipeline
            .run(
                &RequestId::new("cancel"),
                &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
                &harness.binding,
                &cancellation
            )
            .await
            .expect("run"),
        CoreOutcome::Cancelled
    );
    assert!(matches!(
        audit(&harness, "cancel").await.last(),
        Some(EvolutionAuditEvent::Failed { reason }) if reason == "cancelled"
    ));
    assert_eq!(harness.gates.ran().last(), Some(&CoreGate::Test));

    // Cancelled before anything is created.
    create(&harness, core_request("early", &harness.stable_commit, &[])).await;
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    assert_eq!(
        harness
            .pipeline
            .run(
                &RequestId::new("early"),
                b"",
                &harness.binding,
                &cancellation
            )
            .await
            .expect("run"),
        CoreOutcome::Cancelled
    );
    assert!(!worktree_path(&harness, "early").exists());
    assert_eq!(status(&harness, "early").await, EvolutionStatus::Failed);
}

#[tokio::test]
async fn core_snapshot_drift_after_approval_needs_human_check_and_keeps_the_worktree() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("drifted", &harness.stable_commit, &[]),
    )
    .await;
    let outcome = run(
        &harness,
        "drifted",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await;
    let CoreOutcome::AwaitingApproval { worktree, .. } = outcome else {
        panic!("{outcome:?}");
    };
    fs::write(worktree.join("src/runtime/mod.rs"), "tampered\n").expect("tamper");
    assert!(matches!(
        decide(&harness, "drifted", true).await.expect("decide"),
        CoreOutcome::ResumePending { .. }
    ));
    scheduler_resumes(&harness).await.expect("schedule");
    assert_eq!(
        decide(&harness, "drifted", true).await.expect("decide"),
        CoreOutcome::NeedsHumanCheck {
            reason: "worktree drifted since approval".to_string()
        }
    );
    assert_eq!(task_status(&harness, "task").await, "needs_human_check");
    assert_eq!(held_locks(&harness, "task").await, 0);
    assert_eq!(
        status(&harness, "drifted").await,
        EvolutionStatus::NeedsHumanCheck
    );
    assert_eq!(approval_status(&harness, "drifted").await, "approved");
    assert!(
        ticket_consumed(&harness, "drifted").await.is_none(),
        "no ticket on drift"
    );
    assert!(worktree.exists(), "preserved");
    assert_ne!(git(&worktree, &["status", "--porcelain=v1"]), "");
    assert_eq!(
        git(&harness.source, &["rev-parse", "HEAD"]).trim(),
        harness.stable_commit
    );
}

#[tokio::test]
async fn core_lock_conflict_is_resumable() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("locked", &harness.stable_commit, &[]),
    )
    .await;
    run(
        &harness,
        "locked",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await;
    // `decide` never moves the Task onto `Running` itself.
    assert!(matches!(
        decide(&harness, "locked", true).await,
        Ok(CoreOutcome::ResumePending { .. })
    ));
    assert_eq!(
        status(&harness, "locked").await,
        EvolutionStatus::Validating
    );
    assert!(matches!(
        decide(&harness, "locked", true).await,
        Err(EvolutionCoreError::TaskNotRunning {
            status: TaskStatus::Queued
        })
    ));
    SqliteResourceLockRepository::new(harness.pool.clone())
        .acquire_all(ResourceLeaseRequest {
            task_id: TaskId::new("other"),
            attempt_id: AttemptId::new("attempt-other"),
            keys: vec![LOCK_KEY.to_string()],
            now_millis: 9_880_000,
            expires_at_millis: 10_000_000,
        })
        .await
        .expect("hold lock");
    // The scheduler cannot resume while another Task holds the resource.
    assert!(scheduler_resumes(&harness).await.is_err());
    assert_eq!(task_status(&harness, "task").await, "queued");
    // The scheduler resumed the Task, but the lock expired before the Turn ran.
    sqlx::query("UPDATE tasks SET status = 'running' WHERE id = 'task'")
        .execute(&harness.pool)
        .await
        .expect("scheduler moved the task");
    assert!(matches!(
        decide(&harness, "locked", true).await,
        Err(EvolutionCoreError::LockNotHeld { key }) if key == LOCK_KEY
    ));
    assert!(
        ticket_consumed(&harness, "locked").await.is_none(),
        "no ticket without the locks"
    );
    SqliteResourceLockRepository::new(harness.pool.clone())
        .release_all(&TaskId::new("other"), &AttemptId::new("attempt-other"))
        .await
        .expect("release");
    SqliteResourceLockRepository::new(harness.pool.clone())
        .acquire_all(ResourceLeaseRequest {
            task_id: TaskId::new("task"),
            attempt_id: harness.binding.attempt_id.clone(),
            keys: vec![LOCK_KEY.to_string()],
            now_millis: 9_880_000,
            expires_at_millis: 10_000_000,
        })
        .await
        .expect("re-acquire");
    assert!(matches!(
        decide(&harness, "locked", true).await.expect("decide"),
        CoreOutcome::Applied { .. }
    ));
    assert_eq!(status(&harness, "locked").await, EvolutionStatus::Applied);
    assert_eq!(task_status(&harness, "task").await, "completed");
}

#[tokio::test]
async fn core_cleanup_keeps_uncommitted_content_and_records_needs_human_check() {
    let harness = new_harness_with(real_port(), vec![RUNTIME_PREFIX.to_string()], 1_000).await;
    applied(&harness, "dirty").await;
    assert!(matches!(
        harness.pipeline.cleanup(&RequestId::new("dirty")).await,
        Ok(CleanupOutcome::Retained { .. })
    ));
    harness.clock.advance(1_000);
    let worktree = worktree_path(&harness, "dirty");
    fs::write(worktree.join("notes.txt"), b"human notes").expect("dirty");
    assert_eq!(
        harness
            .pipeline
            .cleanup(&RequestId::new("dirty"))
            .await
            .expect("cleanup"),
        CleanupOutcome::Retained {
            reason: "worktree has uncommitted content".to_string()
        }
    );
    assert_eq!(
        status(&harness, "dirty").await,
        EvolutionStatus::NeedsHumanCheck
    );
    assert_eq!(
        fs::read(worktree.join("notes.txt")).expect("kept"),
        b"human notes"
    );
    assert!(branch_exists(&harness.source, "dirty"));
    fs::remove_file(worktree.join("notes.txt")).expect("clean up");
    // A request that ended in `NeedsHumanCheck` keeps its Worktree whatever the window:
    // a clean tree says nothing about gate processes that may still run, and the tree is
    // the evidence a human has to inspect.
    harness.clock.advance(1_000);
    assert_eq!(
        harness
            .pipeline
            .cleanup(&RequestId::new("dirty"))
            .await
            .expect("cleanup"),
        CleanupOutcome::Retained {
            reason: "needs human inspection; remove the worktree manually".to_string()
        }
    );
    assert!(worktree.exists(), "the Worktree is kept for inspection");
    assert!(branch_exists(&harness.source, "dirty"));

    // An applied request is removed once its window elapsed.
    sqlx::query("UPDATE tasks SET status = 'running' WHERE id = 'task'")
        .execute(&harness.pool)
        .await
        .expect("the Task runs again for the next request");
    applied(&harness, "tidy").await;
    harness.clock.advance(1_000);
    let tidy = worktree_path(&harness, "tidy");
    assert_eq!(
        harness
            .pipeline
            .cleanup(&RequestId::new("tidy"))
            .await
            .expect("cleanup"),
        CleanupOutcome::Removed
    );
    assert!(!tidy.exists());
    assert!(!branch_exists(&harness.source, "tidy"));
    assert!(branch_exists(&harness.source, "dirty"));

    // A request that is not final is refused.
    create(&harness, core_request("open", &harness.stable_commit, &[])).await;
    assert!(matches!(
        harness.pipeline.cleanup(&RequestId::new("open")).await,
        Err(EvolutionCoreError::Storage(StorageError::Conflict { .. }))
    ));
}

#[tokio::test]
async fn core_adapter_reads_back_the_real_worktree_path() {
    let source = tempfile::tempdir_in(std::env::temp_dir()).expect("source");
    let data = tempfile::tempdir_in(std::env::temp_dir()).expect("data");
    let source_dir = source.path().to_path_buf();
    git(&source_dir, &["init", "-q", "-b", "main"]);
    write(&source_dir.join("a.txt"), b"a\n");
    git(&source_dir, &["add", "--all"]);
    git(
        &source_dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "base",
            "--no-verify",
        ],
    );
    let head = git(&source_dir, &["rev-parse", "HEAD"]).trim().to_string();
    let port = GitCoreWorktree::new(source_dir.clone(), data.path().join("worktrees"));
    // A colliding `.git/worktrees/<name>` entry forces Git to allocate a different name.
    fs::create_dir_all(source_dir.join(".git/worktrees/collide")).expect("collision");
    let path = port.create("collide", &head).expect("create");
    assert!(path.is_dir(), "{}", path.display());
    assert_eq!(port.resolve("collide").expect("resolve"), path);
    assert_eq!(port.head(&path).expect("head"), head);
    assert_eq!(port.resolve("missing"), Err(CoreWorktreeError::Missing));
    assert_eq!(
        port.create("collide", &head),
        Err(CoreWorktreeError::AlreadyExists)
    );
    port.apply_patch(&path, &patch_adding("b.txt"))
        .expect("apply");
    assert_eq!(port.changed_paths(&path).expect("changed"), vec!["b.txt"]);
    assert!(port.has_uncommitted_changes(&path).expect("dirty"));
    assert_eq!(
        port.remove(&path, "collide"),
        Err(CoreWorktreeError::NotClean)
    );
    port.discard_changes(&path).expect("discard");
    assert!(!port.has_uncommitted_changes(&path).expect("clean"));
    port.apply_patch(&path, &patch_adding("b.txt"))
        .expect("apply");
    let commit = port.commit_all(&path, "collide").expect("commit");
    assert_eq!(
        port.first_parent(&path, &commit).expect("parent"),
        Some(head.clone())
    );
    assert_eq!(
        git(&path, &["log", "-1", "--format=%an <%ae> %s"]).trim(),
        "octog <octog@localhost> evolution: collide"
    );
    port.remove(&path, "collide").expect("remove");
    assert!(!path.exists());
    assert!(!branch_exists(&source_dir, "collide"));
    assert_eq!(git(&source_dir, &["rev-parse", "HEAD"]).trim(), head);
}

#[tokio::test]
async fn core_policy_rejects_malformed_configuration() {
    assert_eq!(
        CorePolicy::new(vec![], 1, 1),
        Err(CorePolicyError::EmptyAllowedPaths)
    );
    for prefix in [
        "",
        "  ",
        "/abs",
        "a/../b",
        ".git",
        "C:\\abs",
        "\\\\server\\share",
    ] {
        assert_eq!(
            CorePolicy::new(vec![prefix.to_string()], 1, 1),
            Err(CorePolicyError::MalformedPrefix(0)),
            "{prefix:?}"
        );
    }
    assert!(CorePolicy::new(vec![RUNTIME_PREFIX.to_string()], 1, 1).is_ok());
    // `.` and empty segments are resolved before the forbidden-path check, for a prefix
    // and for a touched path alike.
    assert_eq!(
        CorePolicy::new(vec!["crates/./octog-supervisor".to_string()], 1, 1),
        Err(CorePolicyError::ForbiddenPrefix(0))
    );
    assert_eq!(
        check_path_policy(
            "crates/./octog-supervisor/x",
            &["crates/./octog-supervisor".to_string()]
        ),
        PathPolicyVerdict::Forbidden
    );
    assert_eq!(
        check_path_policy("src/./runtime/x.rs", &[RUNTIME_PREFIX.to_string()]),
        PathPolicyVerdict::Allowed,
        "a `.` segment inside an allowed path is still allowed"
    );
}

#[tokio::test]
async fn core_rejects_a_worktree_that_changed_during_the_gates() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("rewritten", &harness.stable_commit, &[]),
    )
    .await;
    let allowed = format!("{RUNTIME_PREFIX}extra.rs");
    let rewritten = allowed.clone();
    harness.gates.on_run(move |_: CoreGate, worktree: &Path| {
        // An allowed file is rewritten after the patch was applied: the gated tree is no
        // longer the tree the patch produced, even though every path passes the policy.
        write(&worktree.join(&rewritten), b"pub fn rewritten() {}\n");
    });
    let outcome = run(&harness, "rewritten", &patch_adding(&allowed)).await;
    assert_eq!(
        outcome,
        CoreOutcome::Rejected {
            reason: "worktree changed during gate fmt".to_string()
        }
    );
    // The gate that left the change behind is named, and no later gate ran.
    assert_eq!(harness.gates.ran(), vec![CoreGate::Fmt]);
    assert!(matches!(
        audit(&harness, "rewritten").await.last(),
        Some(EvolutionAuditEvent::ValidationFinished {
            gate: Some(gate),
            passed: false,
            detail: Some(detail),
        }) if gate == "fmt" && detail == "worktree changed during gate fmt"
    ));
    // Nothing was committed and the patch is discarded.
    assert_eq!(
        git(
            &harness.source,
            &["rev-parse", "refs/heads/evolution/rewritten"]
        )
        .trim(),
        harness.stable_commit
    );
    assert_eq!(
        git(
            &worktree_path(&harness, "rewritten"),
            &["status", "--porcelain=v1"]
        ),
        ""
    );
    let approvals: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM approvals")
        .fetch_one(&harness.pool)
        .await
        .expect("approvals");
    assert_eq!(approvals, 0);
}

#[tokio::test]
async fn core_unresolved_gate_cleanup_needs_a_human_and_keeps_the_worktree() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("cleanup", &harness.stable_commit, &[]),
    )
    .await;
    harness.gates.script(
        1,
        vec![Err(GateError::CleanupUnresolved {
            gate: CoreGate::Clippy,
        })],
    );
    let outcome = run(
        &harness,
        "cleanup",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await;
    assert_eq!(
        outcome,
        CoreOutcome::NeedsHumanCheck {
            reason: "gate cleanup unresolved".to_string()
        }
    );
    assert_eq!(
        status(&harness, "cleanup").await,
        EvolutionStatus::NeedsHumanCheck
    );
    assert!(
        harness
            .pipeline
            .metrics()
            .export()
            .contains("gate=\"clippy\"} 1")
    );
    // The patch is still there for inspection; no approval exists.
    let worktree = worktree_path(&harness, "cleanup");
    assert!(worktree.join(format!("{RUNTIME_PREFIX}extra.rs")).exists());
    assert_ne!(
        git(&worktree, &["status", "--porcelain=v1"]),
        "",
        "nothing is discarded"
    );
    let approvals: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM approvals")
        .fetch_one(&harness.pool)
        .await
        .expect("approvals");
    assert_eq!(approvals, 0);
}

#[tokio::test]
async fn core_post_gate_policy_records_the_category_of_a_malformed_path() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("malformed", &harness.stable_commit, &["../escape"]),
    )
    .await;
    let outcome = run(
        &harness,
        "malformed",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await;
    assert_eq!(
        outcome,
        CoreOutcome::Rejected {
            reason: "malformed path".to_string()
        },
        "the raw malformed path never reaches the reason"
    );
    assert!(
        !audit(&harness, "malformed")
            .await
            .iter()
            .any(|event| format!("{event:?}").contains("../escape"))
    );
}

#[tokio::test]
async fn core_adapter_rejects_a_staged_rename_out_of_a_forbidden_path_after_the_gates() {
    // The adapter level: `changed_paths` must return the original path of a rename.
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    let data = tempfile::tempdir_in(std::env::temp_dir()).expect("data");
    let port = GitCoreWorktree::new(harness.source.clone(), data.path().join("worktrees"));
    fs::create_dir_all(harness.source.join("crates/octog-supervisor/src")).expect("mkdir");
    write(
        &harness.source.join("crates/octog-supervisor/src/lib.rs"),
        b"supervisor\n",
    );
    git(&harness.source, &["add", "--all"]);
    git(
        &harness.source,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "sup",
            "--no-verify",
        ],
    );
    let head = git(&harness.source, &["rev-parse", "HEAD"])
        .trim()
        .to_string();
    let worktree = port.create("rename", &head).expect("create");
    git(
        &worktree,
        &["mv", "crates/octog-supervisor/src/lib.rs", "docs/lib.rs"],
    );
    let paths = port.changed_paths(&worktree).expect("changed paths");
    assert!(
        paths.contains(&"crates/octog-supervisor/src/lib.rs".to_string()),
        "the original path of the rename is reported: {paths:?}"
    );
    assert!(paths.contains(&"docs/lib.rs".to_string()));
    // The staged rename is uncommitted content, so the Worktree must be restored first.
    assert_eq!(
        check_path_policy(
            "crates/octog-supervisor/src/lib.rs",
            &[RUNTIME_PREFIX.to_string()]
        ),
        PathPolicyVerdict::Forbidden
    );
    port.discard_changes(&worktree).expect("discard");
    port.remove(&worktree, "rename").expect("remove");
}

#[tokio::test]
async fn core_run_adopts_the_approval_committed_before_a_ledger_failure() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(&harness, core_request("adopt", &harness.stable_commit, &[])).await;
    let patch = patch_adding(&format!("{RUNTIME_PREFIX}extra.rs"));
    // The ledger refuses the `Validating -> AwaitingApproval` write only, after
    // `gate.request` committed the approval and moved the Task.
    sqlx::query(
        "CREATE TRIGGER refuse_adoption BEFORE UPDATE OF status ON evolution_requests
         WHEN NEW.status = 'AwaitingApproval' AND NEW.request_id = 'adopt'
         BEGIN SELECT RAISE(ABORT, 'injected'); END",
    )
    .execute(&harness.pool)
    .await
    .expect("install trigger");
    assert!(
        harness
            .pipeline
            .run(
                &RequestId::new("adopt"),
                &patch,
                &harness.binding,
                &CancellationToken::new(),
            )
            .await
            .is_err(),
        "the injected ledger failure surfaces"
    );
    sqlx::query("DROP TRIGGER refuse_adoption")
        .execute(&harness.pool)
        .await
        .expect("drop trigger");
    let record = harness
        .evolution
        .get(&RequestId::new("adopt"))
        .await
        .expect("record");
    assert_eq!(record.status, EvolutionStatus::Validating);
    assert_eq!(task_status(&harness, "task").await, "waiting_approval");
    assert_eq!(approval_status(&harness, "adopt").await, "requested");
    // The retry finds the approval, writes the reference and requests no second one.
    let CoreOutcome::AwaitingApproval { approval_id, .. } =
        run(&harness, "adopt", &patch).await.expect_awaiting()
    else {
        panic!("expected AwaitingApproval");
    };
    assert_eq!(approval_id, "evolution-adopt");
    assert_eq!(
        status(&harness, "adopt").await,
        EvolutionStatus::AwaitingApproval
    );
    let approvals: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM approvals")
        .fetch_one(&harness.pool)
        .await
        .expect("approvals");
    assert_eq!(approvals, 1);
    assert_eq!(
        audit(&harness, "adopt")
            .await
            .iter()
            .filter(|event| matches!(event, EvolutionAuditEvent::AwaitingApproval { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn core_decide_retries_the_task_transition_when_the_decision_already_exists() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("retry-gate", &harness.stable_commit, &[]),
    )
    .await;
    run(
        &harness,
        "retry-gate",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await;
    // The approval carries the grant but the Task transition never committed.
    sqlx::query("UPDATE approvals SET status = 'approved' WHERE id = 'evolution-retry-gate'")
        .execute(&harness.pool)
        .await
        .expect("force approved");
    assert!(matches!(
        decide(&harness, "retry-gate", true).await.expect("grant"),
        CoreOutcome::ResumePending { .. }
    ));
    assert_eq!(task_status(&harness, "task").await, "queued");
    assert_eq!(decided_rows(&harness, "retry-gate").await, 1);
}

#[tokio::test]
async fn core_resume_after_the_approval_row_was_pruned_reaches_applied() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("pruned", &harness.stable_commit, &[]),
    )
    .await;
    let CoreOutcome::AwaitingApproval { commit, .. } = run(
        &harness,
        "pruned",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await
    else {
        panic!("expected AwaitingApproval");
    };
    assert!(matches!(
        decide(&harness, "pruned", true).await.expect("grant"),
        CoreOutcome::ResumePending { .. }
    ));
    scheduler_resumes(&harness).await.expect("schedule");
    // Startup prunes approvals of Tasks that are no longer waiting.
    sqlx::query("DELETE FROM approvals WHERE id = 'evolution-pruned'")
        .execute(&harness.pool)
        .await
        .expect("prune approval");
    assert_eq!(
        decide(&harness, "pruned", true)
            .await
            .expect("resume without the approval row"),
        CoreOutcome::Applied { commit }
    );
    assert_eq!(status(&harness, "pruned").await, EvolutionStatus::Applied);
    assert_eq!(task_status(&harness, "task").await, "completed");
    assert_eq!(held_locks(&harness, "task").await, 0);
    // Nothing executes after approval, so no ticket was needed.
    assert_eq!(ticket_consumed(&harness, "pruned").await, None);
    let events = audit(&harness, "pruned").await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, EvolutionAuditEvent::HumanDecided { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn core_startup_reconciliation_preserves_the_resume_point_of_a_granted_request() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("restart", &harness.stable_commit, &[]),
    )
    .await;
    let CoreOutcome::AwaitingApproval { commit, .. } = run(
        &harness,
        "restart",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await
    else {
        panic!("expected AwaitingApproval");
    };
    assert!(matches!(
        decide(&harness, "restart", true).await.expect("grant"),
        CoreOutcome::ResumePending { .. }
    ));
    // The process restarts between the grant and the resumed Turn.
    let report = SqliteStartupReconciliation::new(harness.pool.clone())
        .startup_reconciliation()
        .await
        .expect("startup reconciliation");
    assert_eq!(
        report.tasks_requeued, 1,
        "the queued Task is kept for the scheduler"
    );
    let approvals: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM approvals")
        .fetch_one(&harness.pool)
        .await
        .expect("approvals");
    assert_eq!(
        approvals, 0,
        "reconciliation prunes approvals of Tasks no longer waiting"
    );
    assert_eq!(
        status(&harness, "restart").await,
        EvolutionStatus::Validating
    );
    // The decision row is the recovery contract: the resume needs no approval row.
    scheduler_resumes(&harness).await.expect("schedule");
    assert_eq!(
        decide(&harness, "restart", true)
            .await
            .expect("resume after the restart"),
        CoreOutcome::Applied { commit }
    );
    assert_eq!(task_status(&harness, "task").await, "completed");
    assert_eq!(held_locks(&harness, "task").await, 0);
    assert_eq!(ticket_consumed(&harness, "restart").await, None);
    assert_eq!(decided_rows(&harness, "restart").await, 1);
}

#[tokio::test]
async fn core_startup_reconciliation_keeps_a_grant_whose_task_transition_was_lost() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("lost-grant", &harness.stable_commit, &[]),
    )
    .await;
    let CoreOutcome::AwaitingApproval { commit, .. } = run(
        &harness,
        "lost-grant",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await
    else {
        panic!("expected AwaitingApproval");
    };
    // The decision is durable (approval `approved`, `HumanDecided` on record) but the
    // Task still waits; the process restarts before `decide` could call the gate again.
    sqlx::query("UPDATE approvals SET status = 'approved' WHERE id = 'evolution-lost-grant'")
        .execute(&harness.pool)
        .await
        .expect("force approved");
    harness
        .evolution
        .record_status(
            &RequestId::new("lost-grant"),
            EvolutionStatus::AwaitingApproval,
            EvolutionTier::Core,
            &core_request("lost-grant", &harness.stable_commit, &[]).target,
            EvolutionStatus::Validating,
            EvolutionAuditEvent::HumanDecided {
                granted: true,
                approver: "reviewer".to_string(),
                commit: Some(commit.clone()),
                task_id: Some("task".to_string()),
                attempt_id: Some("attempt".to_string()),
                snapshot_hash: None,
            },
            30,
        )
        .await
        .expect("record the grant");
    let report = SqliteStartupReconciliation::new(harness.pool.clone())
        .startup_reconciliation()
        .await
        .expect("startup reconciliation");
    assert_eq!(report.tasks_suspended, 1);
    assert_eq!(task_status(&harness, "task").await, "needs_human_check");
    let approvals: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM approvals")
        .fetch_one(&harness.pool)
        .await
        .expect("approvals");
    assert_eq!(approvals, 0);
    // Nothing moves the Task behind the human's back: the decision stays on record.
    assert!(matches!(
        decide(&harness, "lost-grant", true).await,
        Err(EvolutionCoreError::TaskNotRunning {
            status: TaskStatus::NeedsHumanCheck
        })
    ));
    assert_eq!(decided_rows(&harness, "lost-grant").await, 1);
    // The human re-queues the Task on the legal edge; the grant is then applied from the
    // ledger, with no approval row and no second ticket.
    SqliteTaskLedger::new(harness.pool.clone())
        .commit_transition(TaskTransition {
            task_id: TaskId::new("task"),
            from: TaskStatus::NeedsHumanCheck,
            to: TaskStatus::Queued,
            event_kind: "requeued".to_string(),
            event_payload: "{}".to_string(),
            outbox_event_id: "requeued-task".to_string(),
            outbox_topic: "task.lifecycle".to_string(),
            timestamp_millis: 2_000,
        })
        .await
        .expect("re-queue");
    scheduler_resumes(&harness).await.expect("schedule");
    assert_eq!(
        decide(&harness, "lost-grant", true)
            .await
            .expect("resume after the human re-queue"),
        CoreOutcome::Applied { commit }
    );
    assert_eq!(task_status(&harness, "task").await, "completed");
    assert_eq!(held_locks(&harness, "task").await, 0);
    assert_eq!(ticket_consumed(&harness, "lost-grant").await, None);
    assert_eq!(decided_rows(&harness, "lost-grant").await, 1);
}

#[tokio::test]
async fn core_patch_deleting_a_tracked_file_passes_the_gates() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("deleting", &harness.stable_commit, &[]),
    )
    .await;
    // `git ls-files --cached` still lists the deleted file; the content digest must skip
    // it instead of failing the request before any gate ran.
    let deleted = format!("{RUNTIME_PREFIX}mod.rs");
    let patch = format!(
        "diff --git a/{deleted} b/{deleted}\ndeleted file mode 100644\n--- a/{deleted}\n+++ /dev/null\n@@ -1 +0,0 @@\n-base\n"
    );
    let CoreOutcome::AwaitingApproval { worktree, .. } =
        run(&harness, "deleting", patch.as_bytes()).await
    else {
        panic!("a deletion is a valid patch");
    };
    assert_eq!(harness.gates.ran(), CoreGate::ALL.to_vec());
    assert!(
        !worktree.join(&deleted).exists(),
        "the commit deletes the file"
    );
    assert!(
        audit(&harness, "deleting")
            .await
            .iter()
            .all(|event| !matches!(event, EvolutionAuditEvent::Failed { .. })),
        "no infrastructure failure was recorded"
    );
    assert_eq!(
        status(&harness, "deleting").await,
        EvolutionStatus::AwaitingApproval
    );
}

#[tokio::test]
async fn core_resume_after_the_approval_row_was_pruned_with_a_dirty_worktree_needs_a_human() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("pruned-dirty", &harness.stable_commit, &[]),
    )
    .await;
    let CoreOutcome::AwaitingApproval { worktree, .. } = run(
        &harness,
        "pruned-dirty",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await
    else {
        panic!("expected AwaitingApproval");
    };
    assert!(matches!(
        decide(&harness, "pruned-dirty", true).await.expect("grant"),
        CoreOutcome::ResumePending { .. }
    ));
    scheduler_resumes(&harness).await.expect("schedule");
    sqlx::query("DELETE FROM approvals WHERE id = 'evolution-pruned-dirty'")
        .execute(&harness.pool)
        .await
        .expect("prune approval");
    // An uncommitted edit after the restart: the approved hash is no longer on record,
    // so the clean Worktree is what stands in for it.
    fs::write(worktree.join("docs/guide.md"), "edited after the restart\n").expect("dirty");
    assert_eq!(
        decide(&harness, "pruned-dirty", true)
            .await
            .expect("resume over a dirty Worktree"),
        CoreOutcome::NeedsHumanCheck {
            reason: "worktree drifted since approval".to_string()
        }
    );
    assert_eq!(
        status(&harness, "pruned-dirty").await,
        EvolutionStatus::NeedsHumanCheck
    );
    assert_eq!(task_status(&harness, "task").await, "needs_human_check");
    assert_eq!(held_locks(&harness, "task").await, 0);
    assert!(
        worktree.join("docs/guide.md").exists(),
        "the Worktree is kept for inspection"
    );
}

#[tokio::test]
async fn core_applied_retry_after_a_lost_task_transition_completes_the_task() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("lost-transition", &harness.stable_commit, &[]),
    )
    .await;
    let CoreOutcome::AwaitingApproval { commit, .. } = run(
        &harness,
        "lost-transition",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await
    else {
        panic!("expected AwaitingApproval");
    };
    decide(&harness, "lost-transition", true)
        .await
        .expect("grant");
    scheduler_resumes(&harness).await.expect("schedule");
    // The Operation completed and the approval was consumed, but the `Running ->
    // Completed` transition never committed (the Task stays `Running` with its locks).
    harness.gates.reset_ran();
    let outcome = harness
        .pipeline
        .decide(
            &RequestId::new("lost-transition"),
            &harness.binding,
            true,
            "reviewer",
            &CancellationToken::new(),
        )
        .await
        .expect("first resumed decide");
    assert!(
        matches!(outcome, CoreOutcome::Applied { .. }),
        "{outcome:?}"
    );
    // Replay the crash: put the Task back to `Running` after a simulated lost completion.
    sqlx::query("UPDATE tasks SET status = 'running' WHERE id = 'task'")
        .execute(&harness.pool)
        .await
        .expect("simulate the lost transition");
    SqliteResourceLockRepository::new(harness.pool.clone())
        .acquire_all(ResourceLeaseRequest {
            task_id: TaskId::new("task"),
            attempt_id: harness.binding.attempt_id.clone(),
            keys: vec![LOCK_KEY.to_string()],
            now_millis: 9_880_000,
            expires_at_millis: 10_000_000,
        })
        .await
        .expect("locks");
    assert_eq!(
        harness
            .pipeline
            .decide(
                &RequestId::new("lost-transition"),
                &harness.binding,
                true,
                "reviewer",
                &CancellationToken::new(),
            )
            .await
            .expect("retry"),
        CoreOutcome::Applied { commit }
    );
    assert_eq!(task_status(&harness, "task").await, "completed");
    assert_eq!(held_locks(&harness, "task").await, 0);
    // Exactly one Operation and one ticket: the retry consumed nothing again.
    let tickets: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sandbox_tickets")
        .fetch_one(&harness.pool)
        .await
        .expect("tickets");
    assert_eq!(tickets, 1);
}

#[tokio::test]
async fn core_applied_retry_releases_the_locks_of_a_completed_task() {
    // The completion committed, but the lock release after it failed: a Task already
    // `Completed` must get the release on the next `decide`, not wait for the lease TTL.
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("completed-release", &harness.stable_commit, &[]),
    )
    .await;
    let CoreOutcome::AwaitingApproval { commit, .. } = run(
        &harness,
        "completed-release",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await
    else {
        panic!("expected AwaitingApproval");
    };
    decide(&harness, "completed-release", true)
        .await
        .expect("grant");
    scheduler_resumes(&harness).await.expect("schedule");
    harness.gates.reset_ran();
    let outcome = harness
        .pipeline
        .decide(
            &RequestId::new("completed-release"),
            &harness.binding,
            true,
            "reviewer",
            &CancellationToken::new(),
        )
        .await
        .expect("first resumed decide");
    assert!(
        matches!(outcome, CoreOutcome::Applied { .. }),
        "{outcome:?}"
    );
    assert_eq!(task_status(&harness, "task").await, "completed");
    assert_eq!(held_locks(&harness, "task").await, 0);
    // The release that failed after the completion: the leases are still held.
    SqliteResourceLockRepository::new(harness.pool.clone())
        .acquire_all(ResourceLeaseRequest {
            task_id: TaskId::new("task"),
            attempt_id: harness.binding.attempt_id.clone(),
            keys: vec![LOCK_KEY.to_string()],
            now_millis: 9_880_000,
            expires_at_millis: 10_000_000,
        })
        .await
        .expect("locks");
    assert_eq!(held_locks(&harness, "task").await, 1);
    assert_eq!(
        harness
            .pipeline
            .decide(
                &RequestId::new("completed-release"),
                &harness.binding,
                true,
                "reviewer",
                &CancellationToken::new(),
            )
            .await
            .expect("retry"),
        CoreOutcome::Applied { commit }
    );
    assert_eq!(
        held_locks(&harness, "task").await,
        0,
        "the retry released the leases"
    );
    assert_eq!(task_status(&harness, "task").await, "completed");
}

#[tokio::test]
async fn core_fenced_release_keeps_the_leases_of_a_requeued_task() {
    // A human requeue (`NeedsHumanCheck -> Queued`) and a scheduler lease that commit
    // before the halt's release: the release is fenced on the Task status inside the
    // lock transaction and must not delete the new leases.
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    let locks = SqliteResourceLockRepository::new(harness.pool.clone());
    let set_status = |status: &'static str| {
        let pool = harness.pool.clone();
        async move {
            sqlx::query("UPDATE tasks SET status = ? WHERE id = 'task'")
                .bind(status)
                .execute(&pool)
                .await
                .expect("status");
        }
    };
    set_status("needs_human_check").await;
    locks
        .acquire_all(ResourceLeaseRequest {
            task_id: TaskId::new("task"),
            attempt_id: harness.binding.attempt_id.clone(),
            keys: vec![LOCK_KEY.to_string()],
            now_millis: 9_880_000,
            expires_at_millis: 10_000_000,
        })
        .await
        .expect("halted leases");
    // The requeue lands first: the halt's release finds `queued` and keeps the leases.
    set_status("queued").await;
    locks
        .acquire_all(ResourceLeaseRequest {
            task_id: TaskId::new("task"),
            attempt_id: harness.binding.attempt_id.clone(),
            keys: vec![LOCK_KEY.to_string()],
            now_millis: 19_880_000,
            expires_at_millis: 20_000_000,
        })
        .await
        .expect("renewed by the scheduler");
    assert_eq!(
        locks
            .release_all_if_status(
                &TaskId::new("task"),
                &harness.binding.attempt_id,
                &[TaskStatus::NeedsHumanCheck],
            )
            .await
            .expect("fenced release"),
        0
    );
    assert_eq!(
        held_locks(&harness, "task").await,
        1,
        "the requeue kept its lease"
    );
    assert_eq!(
        locks
            .release_all_if_status(
                &TaskId::new("task"),
                &harness.binding.attempt_id,
                &[TaskStatus::Completed],
            )
            .await
            .expect("completion fence"),
        0
    );
    assert_eq!(held_locks(&harness, "task").await, 1);
    // Still halted: the same call releases everything the Task holds.
    set_status("needs_human_check").await;
    assert_eq!(
        locks
            .release_all_if_status(
                &TaskId::new("task"),
                &harness.binding.attempt_id,
                &[TaskStatus::NeedsHumanCheck],
            )
            .await
            .expect("fenced release"),
        1
    );
    assert_eq!(held_locks(&harness, "task").await, 0);
}

#[tokio::test]
async fn core_a_gate_that_mutates_and_a_later_gate_that_restores_are_still_rejected() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("restore", &harness.stable_commit, &[]),
    )
    .await;
    let allowed = format!("{RUNTIME_PREFIX}extra.rs");
    let mutated = allowed.clone();
    let restored = allowed.clone();
    harness
        .gates
        .on_run(move |gate: CoreGate, worktree: &Path| {
            match gate {
                // The first gate rewrites an allowed file ...
                CoreGate::Fmt => write(&worktree.join(&mutated), b"pub fn rewritten() {}\n"),
                // ... and the second would put the original bytes back, so that a digest
                // taken only after the last gate would see no difference.
                CoreGate::Clippy => write(&worktree.join(&restored), b"pub fn extra() {}\n"),
                _ => {}
            }
        });
    let outcome = run(&harness, "restore", &patch_adding(&allowed)).await;
    assert_eq!(
        outcome,
        CoreOutcome::Rejected {
            reason: "worktree changed during gate fmt".to_string()
        }
    );
    // The restoring gate never ran: the tree is checked after every gate.
    assert_eq!(harness.gates.ran(), vec![CoreGate::Fmt]);
    assert_eq!(
        git(
            &harness.source,
            &["rev-parse", "refs/heads/evolution/restore"]
        )
        .trim(),
        harness.stable_commit
    );
}

#[tokio::test]
async fn core_adapter_refuses_to_apply_onto_a_dirty_worktree() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    let port = real_port()(&harness.source, &harness.data_dir.join("worktrees"));
    let worktree = port
        .create("dirty-apply", &harness.stable_commit)
        .expect("create");
    write(&worktree.join("notes.txt"), b"unrelated edit");
    assert_eq!(
        port.apply_patch(&worktree, &patch_adding(&format!("{RUNTIME_PREFIX}x.rs"))),
        Err(CoreWorktreeError::NotClean),
        "a dirty Worktree is refused before Git runs"
    );
    assert_eq!(
        fs::read(worktree.join("notes.txt")).expect("kept"),
        b"unrelated edit",
        "the pre-existing edit is preserved"
    );
    assert!(!worktree.join(format!("{RUNTIME_PREFIX}x.rs")).exists());
}

#[tokio::test]
async fn core_adapter_digest_binds_the_mode_and_tolerates_a_directory_replacement() {
    let source = tempfile::tempdir_in(std::env::temp_dir()).expect("source");
    let data = tempfile::tempdir_in(std::env::temp_dir()).expect("data");
    let source_dir = source.path().to_path_buf();
    git(&source_dir, &["init", "-q", "-b", "main"]);
    write(&source_dir.join("a.txt"), b"a\n");
    git(&source_dir, &["add", "--all"]);
    git(
        &source_dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "base",
            "--no-verify",
        ],
    );
    let head = git(&source_dir, &["rev-parse", "HEAD"]).trim().to_string();
    let port = GitCoreWorktree::new(source_dir.clone(), data.path().join("worktrees"));
    let worktree = port.create("digest", &head).expect("create");
    let before = port.content_digest(&worktree).expect("digest");

    // A working-tree-only mode change is what `git add --all` stages: the digest reads
    // the mode from disk, not from the index. Windows records no executable bit.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let original = fs::metadata(worktree.join("a.txt"))
            .expect("metadata")
            .permissions();
        let mut executable = original.clone();
        executable.set_mode(0o755);
        fs::set_permissions(worktree.join("a.txt"), executable).expect("chmod +x");
        assert_ne!(port.content_digest(&worktree).expect("digest"), before);
        fs::set_permissions(worktree.join("a.txt"), original).expect("chmod -x");
        assert_eq!(port.content_digest(&worktree).expect("digest"), before);
    }
    // An index-only mode change is what a commit would record: bound as well.
    git(&worktree, &["update-index", "--chmod=+x", "a.txt"]);
    assert_ne!(port.content_digest(&worktree).expect("digest"), before);
    git(&worktree, &["update-index", "--chmod=-x", "a.txt"]);
    assert_eq!(port.content_digest(&worktree).expect("digest"), before);

    // Deleting a tracked file and adding a directory of the same name: the former file
    // entry contributes nothing, its child is digested.
    let replacement = "diff --git a/a.txt b/a.txt\ndeleted file mode 100644\n--- a/a.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-a\ndiff --git a/a.txt/child b/a.txt/child\nnew file mode 100644\n--- /dev/null\n+++ b/a.txt/child\n@@ -0,0 +1 @@\n+c\n";
    port.apply_patch(&worktree, replacement.as_bytes())
        .expect("Git accepts the replacement");
    assert_ne!(port.content_digest(&worktree).expect("digest"), before);
}

/// A throwaway primary checkout with the tracked files `a.txt` and `item/child`, and the
/// Core port over it with one Worktree `id`. The temp directories are returned so they
/// outlive the caller.
fn digest_fixture(id: &str) -> (TempDir, TempDir, PathBuf, GitCoreWorktree, PathBuf) {
    let source = tempfile::tempdir_in(std::env::temp_dir()).expect("source");
    let data = tempfile::tempdir_in(std::env::temp_dir()).expect("data");
    let source_dir = source.path().to_path_buf();
    git(&source_dir, &["init", "-q", "-b", "main"]);
    write(&source_dir.join("a.txt"), b"a\n");
    write(&source_dir.join("item").join("child"), b"c\n");
    git(&source_dir, &["add", "--all"]);
    git(
        &source_dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "base",
            "--no-verify",
        ],
    );
    let head = git(&source_dir, &["rev-parse", "HEAD"]).trim().to_string();
    let port = GitCoreWorktree::new(source_dir.clone(), data.path().join("worktrees"));
    let worktree = port.create(id, &head).expect("create");
    (source, data, source_dir, port, worktree)
}

#[tokio::test]
async fn core_adapter_digest_accepts_a_file_that_replaced_a_tracked_directory() {
    let (_source, _data, _source_dir, port, worktree) = digest_fixture("dir-to-file");
    let before = port.content_digest(&worktree).expect("digest");
    // `item/child` stays in the index after this patch; its lookup now answers
    // `ENOTDIR`, which must read as absent rather than fail the request before any gate.
    let replacement = "diff --git a/item/child b/item/child\ndeleted file mode 100644\n--- a/item/child\n+++ /dev/null\n@@ -1 +0,0 @@\n-c\ndiff --git a/item b/item\nnew file mode 100644\n--- /dev/null\n+++ b/item\n@@ -0,0 +1 @@\n+file\n";
    port.apply_patch(&worktree, replacement.as_bytes())
        .expect("Git accepts the replacement");
    let after = port.content_digest(&worktree).expect("digest");
    assert_ne!(after, before);
    let listed = port.changed_paths(&worktree).expect("changed paths");
    assert!(listed.contains(&"item".to_string()), "{listed:?}");
}

#[tokio::test]
async fn core_adapter_untracked_files_count_as_uncommitted_despite_the_repository_setting() {
    let (_source, _data, _source_dir, port, worktree) = digest_fixture("untracked-hidden");
    git(&worktree, &["config", "status.showUntrackedFiles", "no"]);
    assert!(
        !port.has_uncommitted_changes(&worktree).expect("clean"),
        "a fresh Worktree is clean"
    );
    write(&worktree.join("notes.txt"), b"operator file");
    assert!(
        port.has_uncommitted_changes(&worktree).expect("status"),
        "the untracked file counts regardless of status.showUntrackedFiles"
    );
    assert_eq!(
        port.apply_patch(&worktree, &patch_adding(&format!("{RUNTIME_PREFIX}x.rs"))),
        Err(CoreWorktreeError::NotClean),
        "the apply is refused before Git runs, so nothing can later `git clean` the file"
    );
    assert_eq!(
        fs::read(worktree.join("notes.txt")).expect("kept"),
        b"operator file"
    );
}

#[tokio::test]
async fn core_adapter_ignored_files_are_seen_despite_the_repository_setting() {
    let (_source, _data, source_dir, port, worktree) = digest_fixture("ignored-hidden");
    git(&worktree, &["config", "status.showUntrackedFiles", "no"]);
    fs::create_dir_all(source_dir.join(".git/info")).expect("info dir");
    fs::write(source_dir.join(".git/info/exclude"), "target/\nnotes.log\n").expect("exclude");
    assert!(
        !port.has_ignored_files(&worktree).expect("ignored check"),
        "nothing ignored yet"
    );
    write(&worktree.join("target").join("out"), b"build output");
    assert!(
        !port.has_ignored_files(&worktree).expect("ignored check"),
        "the gate build output is the managed exception"
    );
    write(&worktree.join("notes.log"), b"operator log");
    assert!(
        port.has_ignored_files(&worktree).expect("ignored check"),
        "status.showUntrackedFiles=no must not hide ignored files from the retention guard"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn core_adapter_digest_keeps_symlink_targets_apart_byte_for_byte() {
    let (_source, _data, _source_dir, port, worktree) = digest_fixture("symlink-bytes");
    let link = worktree.join("link");
    std::os::unix::fs::symlink("a\\b", &link).expect("symlink");
    let backslash = port.content_digest(&worktree).expect("digest");
    fs::remove_file(&link).expect("remove");
    std::os::unix::fs::symlink("a/b", &link).expect("symlink");
    let slash = port.content_digest(&worktree).expect("digest");
    assert_ne!(
        backslash, slash,
        "targets that differ only in a separator are different trees"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn core_adapter_digest_refuses_a_fifo_without_opening_it() {
    let (_source, _data, _source_dir, port, worktree) = digest_fixture("fifo");
    fs::remove_file(worktree.join("a.txt")).expect("remove");
    let status = Command::new("mkfifo")
        .arg(worktree.join("a.txt"))
        .status()
        .expect("mkfifo");
    assert!(status.success(), "mkfifo");
    // A read would block until a writer appears; the digest must refuse the type first.
    assert_eq!(
        port.content_digest(&worktree),
        Err(CoreWorktreeError::NotRegularFile("fifo"))
    );
}

#[tokio::test]
async fn core_adapter_refuses_a_start_point_that_is_not_a_commit_object() {
    let (source, _data, source_dir, port, _worktree) = digest_fixture("unused");
    // An annotated tag names a tag object, not the commit it points to.
    git(&source_dir, &["tag", "-a", "-m", "release", "v1"]);
    let tag_object = git(&source_dir, &["rev-parse", "v1"]).trim().to_string();
    let commit = git(&source_dir, &["rev-parse", "v1^{commit}"])
        .trim()
        .to_string();
    assert_ne!(tag_object, commit, "the tag id is a tag object");
    assert_eq!(
        port.create("tag-start", &tag_object),
        Err(CoreWorktreeError::Git("worktree add")),
        "a non-commit object is refused before `worktree add` runs"
    );
    assert!(
        !source.path().join("worktrees/tag-start").exists(),
        "no Worktree was created"
    );
    assert!(
        !branch_exists(&source_dir, "tag-start"),
        "no branch was created"
    );
    assert!(
        port.create("tag-start", &commit).is_ok(),
        "the commit itself is accepted"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn core_adapter_resolve_reports_a_deleted_checkout_as_missing() {
    let (_source, _data, _source_dir, port, worktree) = digest_fixture("deleted");
    fs::remove_dir_all(&worktree).expect("delete the checkout behind Git's back");
    // `worktree list` still carries the branch on a `prunable` record: that is not a
    // Worktree, and the pipeline must see `Missing` rather than fail later in `head`.
    assert_eq!(port.resolve("deleted"), Err(CoreWorktreeError::Missing));
}

#[tokio::test]
async fn core_adapter_prunes_a_stale_registration_before_deleting_the_branch() {
    let (_source, _data, source_dir, port, worktree) = digest_fixture("stale");
    fs::remove_dir_all(&worktree).expect("delete the checkout behind Git's back");
    // Git still names the branch as checked out by the stale registration and would
    // refuse `branch -D`; the cleanup prunes the registration first, then deletes the
    // branch, and a second call reports the branch as absent.
    assert_eq!(port.resolve("stale"), Err(CoreWorktreeError::Missing));
    assert_eq!(port.remove_branch("stale"), Ok(true));
    assert!(!branch_exists(&source_dir, "stale"), "the branch is gone");
    assert_eq!(port.remove_branch("stale"), Ok(false));
}

#[tokio::test]
async fn core_adapter_keeps_the_branch_of_a_checkout_directory_that_still_exists() {
    let (_source, _data, source_dir, port, worktree) = digest_fixture("gitless");
    fs::remove_file(worktree.join(".git")).expect("drop the gitfile");
    // The directory is not a Worktree anymore but it is still on disk: nothing is
    // pruned or deleted, and the branch stays until a human decides.
    assert_eq!(port.resolve("gitless"), Err(CoreWorktreeError::Missing));
    assert_eq!(
        port.remove_branch("gitless"),
        Err(CoreWorktreeError::CleanupUnresolved)
    );
    assert!(worktree.is_dir(), "the directory was not removed");
    assert!(branch_exists(&source_dir, "gitless"), "the branch was kept");
}

#[tokio::test]
async fn core_adapter_discard_reports_a_nested_checkout_it_cannot_remove() {
    let (_source, _data, _source_dir, port, worktree) = digest_fixture("nested");
    let nested = worktree.join("vendor/nested");
    write(&nested.join("README.md"), b"nested\n");
    git(&nested, &["init", "-q", "-b", "main"]);
    git(&nested, &["add", "--all"]);
    git(&nested, &["commit", "-qm", "nested", "--no-verify"]);
    write(&worktree.join("loose.txt"), b"untracked\n");
    // `git clean -fd` removes the loose file and keeps the nested checkout; the caller
    // must learn that the Worktree is not clean instead of trusting the exit code.
    assert_eq!(
        port.discard_changes(&worktree),
        Err(CoreWorktreeError::CleanupUnresolved)
    );
    assert!(
        !worktree.join("loose.txt").exists(),
        "the loose file is gone"
    );
    assert!(nested.join(".git").exists(), "nothing was force-deleted");
    fs::remove_dir_all(worktree.join("vendor")).expect("remove the nested checkout");
    port.discard_changes(&worktree)
        .expect("clean once the checkout is gone");
}

#[tokio::test]
async fn core_adapter_keeps_an_ignored_file_named_target_but_not_the_output_directory() {
    let (_source, _data, source_dir, port, worktree) = digest_fixture("target-file");
    fs::create_dir_all(source_dir.join(".git/info")).expect("info dir");
    fs::write(source_dir.join(".git/info/exclude"), "target\n").expect("exclude");
    // A regular file named `target` is ignored but is not the gate build output.
    write(&worktree.join("target"), b"operator file\n");
    assert!(
        port.has_ignored_files(&worktree).expect("ignored check"),
        "an ignored regular file named `target` must be retained"
    );
    fs::remove_file(worktree.join("target")).expect("remove");
    write(
        &worktree.join("target").join("debug").join("out"),
        b"build\n",
    );
    assert!(
        !port.has_ignored_files(&worktree).expect("ignored check"),
        "the `target/` directory is the managed exception"
    );
}

#[tokio::test]
async fn core_cleanup_keeps_ignored_files_but_removes_the_gate_build_output() {
    let harness = new_harness_with(real_port(), vec![RUNTIME_PREFIX.to_string()], 1_000).await;
    // The source has no ignore rules; the common `info/exclude` applies to every Worktree.
    fs::create_dir_all(harness.source.join(".git/info")).expect("info dir");
    fs::write(
        harness.source.join(".git/info/exclude"),
        "target/\nnotes.log\n",
    )
    .expect("exclude");
    applied(&harness, "built").await;
    harness.clock.advance(1_000);
    let built = worktree_path(&harness, "built");
    fs::create_dir_all(built.join("target/debug")).expect("build output");
    write(&built.join("target/debug/out.bin"), b"gate output");
    assert_eq!(
        harness
            .pipeline
            .cleanup(&RequestId::new("built"))
            .await
            .expect("cleanup"),
        CleanupOutcome::Removed,
        "the gate build output is disposable"
    );
    assert!(!built.exists());

    sqlx::query("UPDATE tasks SET status = 'running' WHERE id = 'task'")
        .execute(&harness.pool)
        .await
        .expect("the Task runs again for the next request");
    applied(&harness, "noted").await;
    harness.clock.advance(1_000);
    let noted = worktree_path(&harness, "noted");
    write(&noted.join("notes.log"), b"operator notes");
    assert_eq!(
        harness
            .pipeline
            .cleanup(&RequestId::new("noted"))
            .await
            .expect("cleanup"),
        CleanupOutcome::Retained {
            reason: "ignored files present; remove the worktree manually".to_string()
        }
    );
    assert_eq!(
        fs::read(noted.join("notes.log")).expect("kept"),
        b"operator notes"
    );
    assert!(branch_exists(&harness.source, "noted"));
}

#[tokio::test]
async fn core_another_task_cannot_resume_a_pruned_decision() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("foreign", &harness.stable_commit, &[]),
    )
    .await;
    run(
        &harness,
        "foreign",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await;
    assert!(matches!(
        decide(&harness, "foreign", true).await.expect("grant"),
        CoreOutcome::ResumePending { .. }
    ));
    scheduler_resumes(&harness).await.expect("schedule");
    sqlx::query("DELETE FROM approvals WHERE id = 'evolution-foreign'")
        .execute(&harness.pool)
        .await
        .expect("prune approval");
    let other = CoreApprovalBinding {
        task_id: TaskId::new("other"),
        attempt_id: AttemptId::new("attempt-other"),
        session_id: "session".to_string(),
    };
    // The durable binding is checked before any recovery branch: a foreign binding is
    // refused without a write, as with a live approval, and no Task is touched.
    assert!(matches!(
        harness
            .pipeline
            .decide(
                &RequestId::new("foreign"),
                &other,
                true,
                "reviewer",
                &CancellationToken::new(),
            )
            .await
            .expect_err("the foreign Task is refused"),
        EvolutionCoreError::BindingMismatch
    ));
    assert_eq!(
        status(&harness, "foreign").await,
        EvolutionStatus::Validating
    );
    // The harness seeds `other` as `running`: the refusal wrote nothing on it.
    assert_eq!(task_status(&harness, "other").await, "running");
    assert_eq!(task_status(&harness, "task").await, "running");
    assert_eq!(held_locks(&harness, "task").await, 1, "locks kept");
    assert_eq!(decided_rows(&harness, "foreign").await, 1);
    let decision = audit(&harness, "foreign")
        .await
        .into_iter()
        .find_map(|event| match event {
            EvolutionAuditEvent::HumanDecided {
                task_id,
                attempt_id,
                ..
            } => Some((task_id, attempt_id)),
            _ => None,
        })
        .expect("the decision names its binding");
    assert_eq!(
        decision,
        (Some("task".to_string()), Some("attempt".to_string()))
    );
}

#[tokio::test]
async fn core_no_ticket_completion_is_retried_after_a_lost_task_write() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("lost-ticketless", &harness.stable_commit, &[]),
    )
    .await;
    let CoreOutcome::AwaitingApproval { commit, .. } = run(
        &harness,
        "lost-ticketless",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await
    else {
        panic!("expected AwaitingApproval");
    };
    decide(&harness, "lost-ticketless", true)
        .await
        .expect("grant");
    scheduler_resumes(&harness).await.expect("schedule");
    sqlx::query("DELETE FROM approvals WHERE id = 'evolution-lost-ticketless'")
        .execute(&harness.pool)
        .await
        .expect("prune approval");
    // `Applied` is recorded, then the `Running -> Completed` write is lost.
    sqlx::query(
        "CREATE TRIGGER refuse_completion BEFORE UPDATE OF status ON tasks
         WHEN NEW.status = 'completed' BEGIN SELECT RAISE(ABORT, 'injected'); END",
    )
    .execute(&harness.pool)
    .await
    .expect("install trigger");
    assert!(decide(&harness, "lost-ticketless", true).await.is_err());
    sqlx::query("DROP TRIGGER refuse_completion")
        .execute(&harness.pool)
        .await
        .expect("drop trigger");
    assert_eq!(
        status(&harness, "lost-ticketless").await,
        EvolutionStatus::Applied
    );
    assert_eq!(task_status(&harness, "task").await, "running");
    assert_eq!(
        decide(&harness, "lost-ticketless", true)
            .await
            .expect("the completion is retried"),
        CoreOutcome::Applied { commit }
    );
    assert_eq!(task_status(&harness, "task").await, "completed");
    assert_eq!(held_locks(&harness, "task").await, 0);
    assert_eq!(ticket_consumed(&harness, "lost-ticketless").await, None);
}

#[tokio::test]
async fn core_decision_is_durable_before_the_task_can_resume() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("durable", &harness.stable_commit, &[]),
    )
    .await;
    run(
        &harness,
        "durable",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await;
    // The gate's own transaction (approval row + Task transition) is lost: the decision
    // is already on record, so the retry completes it with one `HumanDecided`.
    sqlx::query(
        "CREATE TRIGGER refuse_gate BEFORE UPDATE OF status ON approvals
         WHEN NEW.id = 'evolution-durable' BEGIN SELECT RAISE(ABORT, 'injected'); END",
    )
    .execute(&harness.pool)
    .await
    .expect("install trigger");
    assert!(decide(&harness, "durable", true).await.is_err());
    sqlx::query("DROP TRIGGER refuse_gate")
        .execute(&harness.pool)
        .await
        .expect("drop trigger");
    assert_eq!(
        status(&harness, "durable").await,
        EvolutionStatus::Validating
    );
    assert_eq!(decided_rows(&harness, "durable").await, 1);
    assert_eq!(task_status(&harness, "task").await, "waiting_approval");
    assert_eq!(approval_status(&harness, "durable").await, "requested");
    assert!(matches!(
        decide(&harness, "durable", true).await.expect("retry"),
        CoreOutcome::ResumePending { .. }
    ));
    assert_eq!(decided_rows(&harness, "durable").await, 1);
    assert_eq!(task_status(&harness, "task").await, "queued");
    scheduler_resumes(&harness).await.expect("schedule");
    assert!(matches!(
        decide(&harness, "durable", true).await.expect("resume"),
        CoreOutcome::Applied { .. }
    ));
    assert_eq!(decided_rows(&harness, "durable").await, 1);
}

#[tokio::test]
async fn core_discards_the_patch_even_when_the_rejected_write_fails() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("ledger-down", &harness.stable_commit, &[]),
    )
    .await;
    harness.gates.script(
        0,
        vec![Err(GateError::Timeout {
            gate: CoreGate::Fmt,
        })],
    );
    sqlx::query(
        "CREATE TRIGGER refuse_rejected BEFORE UPDATE OF status ON evolution_requests
         WHEN NEW.status = 'Rejected' BEGIN SELECT RAISE(ABORT, 'injected'); END",
    )
    .execute(&harness.pool)
    .await
    .expect("install trigger");
    assert!(
        harness
            .pipeline
            .run(
                &RequestId::new("ledger-down"),
                &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
                &harness.binding,
                &CancellationToken::new(),
            )
            .await
            .is_err(),
        "the ledger error surfaces"
    );
    // The restore does not depend on the status write.
    assert_eq!(
        git(
            &worktree_path(&harness, "ledger-down"),
            &["status", "--porcelain=v1"]
        ),
        "",
        "the applied patch was discarded"
    );
}

#[tokio::test]
async fn core_pruned_denial_takes_the_waiting_task_off_the_approval() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("denied-gone", &harness.stable_commit, &[]),
    )
    .await;
    run(
        &harness,
        "denied-gone",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await;
    // The refusal is on record, the gate's Task transition was lost and startup pruned
    // the approval: nothing is left for the gate to deny.
    harness
        .evolution
        .record_status(
            &RequestId::new("denied-gone"),
            EvolutionStatus::AwaitingApproval,
            EvolutionTier::Core,
            &core_request("denied-gone", &harness.stable_commit, &[]).target,
            EvolutionStatus::Rejected,
            EvolutionAuditEvent::HumanDecided {
                granted: false,
                approver: "reviewer".to_string(),
                commit: None,
                task_id: Some("task".to_string()),
                attempt_id: Some("attempt".to_string()),
                snapshot_hash: None,
            },
            30,
        )
        .await
        .expect("record the refusal");
    sqlx::query("DELETE FROM approvals WHERE id = 'evolution-denied-gone'")
        .execute(&harness.pool)
        .await
        .expect("prune approval");
    assert_eq!(task_status(&harness, "task").await, "waiting_approval");
    assert_eq!(
        decide(&harness, "denied-gone", false)
            .await
            .expect("the waiting Task is taken off the approval"),
        CoreOutcome::NeedsHumanCheck {
            reason: "rejection recorded; approval row pruned".to_string()
        }
    );
    assert_eq!(
        status(&harness, "denied-gone").await,
        EvolutionStatus::NeedsHumanCheck
    );
    assert_eq!(task_status(&harness, "task").await, "needs_human_check");
    assert_eq!(decided_rows(&harness, "denied-gone").await, 1);
}

#[tokio::test]
async fn core_head_drift_before_the_decision_needs_a_human() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("drifted-head", &harness.stable_commit, &[]),
    )
    .await;
    let CoreOutcome::AwaitingApproval { worktree, .. } = run(
        &harness,
        "drifted-head",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await
    else {
        panic!("expected AwaitingApproval");
    };
    // The Worktree moved past the commit the approval names before anyone decided.
    git(
        &worktree,
        &["commit", "--allow-empty", "-qm", "drift", "--no-verify"],
    );
    assert_eq!(
        decide(&harness, "drifted-head", true)
            .await
            .expect("drift is not a bare error"),
        CoreOutcome::NeedsHumanCheck {
            reason: "worktree drifted before the decision".to_string()
        }
    );
    assert_eq!(
        status(&harness, "drifted-head").await,
        EvolutionStatus::NeedsHumanCheck
    );
    assert_eq!(task_status(&harness, "task").await, "needs_human_check");
    // No decision was recorded over a commit nobody saw.
    assert_eq!(decided_rows(&harness, "drifted-head").await, 0);
    assert_eq!(approval_status(&harness, "drifted-head").await, "requested");
}

#[tokio::test]
async fn core_transient_worktree_read_failure_before_the_decision_is_not_a_halt() {
    let port = resolve_error_port();
    let harness = new_harness(port, vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("git-down", &harness.stable_commit, &[]),
    )
    .await;
    // `run` works on the path Git allocated; only `decide` resolves it again.
    assert!(matches!(
        run(
            &harness,
            "git-down",
            &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
        )
        .await,
        CoreOutcome::AwaitingApproval { .. }
    ));
    // Every Git failure that is not a confirmed `Missing` stays an error: a transient
    // read failure must not become a permanent halt of a request that is still decidable.
    assert!(matches!(
        harness
            .pipeline
            .decide(
                &RequestId::new("git-down"),
                &harness.binding,
                true,
                "reviewer",
                &CancellationToken::new(),
            )
            .await,
        Err(EvolutionCoreError::Worktree(CoreWorktreeError::Git(_)))
    ));
    assert_eq!(
        status(&harness, "git-down").await,
        EvolutionStatus::AwaitingApproval
    );
    assert_eq!(task_status(&harness, "task").await, "waiting_approval");
    assert_eq!(decided_rows(&harness, "git-down").await, 0);
}

#[tokio::test]
async fn core_running_halt_is_retried_after_a_lost_evolution_write() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("run-halt", &harness.stable_commit, &[]),
    )
    .await;
    let CoreOutcome::AwaitingApproval { worktree, .. } = run(
        &harness,
        "run-halt",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await
    else {
        panic!("expected AwaitingApproval");
    };
    assert!(matches!(
        decide(&harness, "run-halt", true).await.expect("grant"),
        CoreOutcome::ResumePending { .. }
    ));
    scheduler_resumes(&harness).await.expect("schedule");
    fs::write(worktree.join("src/runtime/mod.rs"), "tampered\n").expect("tamper");
    // The Task moves off `Running` first, then the evolution write fails.
    sqlx::query(
        "CREATE TRIGGER refuse_halt BEFORE UPDATE OF status ON evolution_requests
         WHEN NEW.status = 'NeedsHumanCheck' AND NEW.request_id = 'run-halt'
         BEGIN SELECT RAISE(ABORT, 'injected'); END",
    )
    .execute(&harness.pool)
    .await
    .expect("install trigger");
    assert!(decide(&harness, "run-halt", true).await.is_err());
    assert_eq!(task_status(&harness, "task").await, "needs_human_check");
    assert_eq!(
        held_locks(&harness, "task").await,
        0,
        "the Task step released the locks"
    );
    assert_eq!(
        status(&harness, "run-halt").await,
        EvolutionStatus::Validating
    );
    sqlx::query("DROP TRIGGER refuse_halt")
        .execute(&harness.pool)
        .await
        .expect("drop trigger");
    // Before the fix this retry was refused as a status conflict forever.
    assert_eq!(
        decide(&harness, "run-halt", true).await.expect("retry"),
        CoreOutcome::NeedsHumanCheck {
            reason: "worktree drifted since approval".to_string()
        }
    );
    assert_eq!(
        status(&harness, "run-halt").await,
        EvolutionStatus::NeedsHumanCheck
    );
    let halts: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM task_events WHERE task_id = 'task' AND kind = 'evolution_needs_human_check'",
    )
    .fetch_one(&harness.pool)
    .await
    .expect("events");
    assert_eq!(halts, 1, "the Task transition ran once");
}

#[tokio::test]
async fn core_committed_waiting_halt_is_recovered_after_startup_prunes_the_approval() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("pruned-halt", &harness.stable_commit, &[]),
    )
    .await;
    let CoreOutcome::AwaitingApproval { worktree, .. } = run(
        &harness,
        "pruned-halt",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await
    else {
        panic!("expected AwaitingApproval");
    };
    git(
        &worktree,
        &["commit", "--allow-empty", "-qm", "drift", "--no-verify"],
    );
    sqlx::query(
        "CREATE TRIGGER refuse_halt BEFORE UPDATE OF status ON evolution_requests
         WHEN NEW.status = 'NeedsHumanCheck' AND NEW.request_id = 'pruned-halt'
         BEGIN SELECT RAISE(ABORT, 'injected'); END",
    )
    .execute(&harness.pool)
    .await
    .expect("install trigger");
    assert!(decide(&harness, "pruned-halt", true).await.is_err());
    sqlx::query("DROP TRIGGER refuse_halt")
        .execute(&harness.pool)
        .await
        .expect("drop trigger");
    assert_eq!(task_status(&harness, "task").await, "needs_human_check");
    assert_eq!(
        status(&harness, "pruned-halt").await,
        EvolutionStatus::AwaitingApproval
    );
    assert_eq!(decided_rows(&harness, "pruned-halt").await, 0);
    // The restart: reconciliation prunes the approval of a Task that no longer waits, so
    // neither an approval row nor a decision row is left to vouch for the request.
    SqliteStartupReconciliation::new(harness.pool.clone())
        .startup_reconciliation()
        .await
        .expect("startup reconciliation");
    let approvals: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM approvals WHERE id = 'evolution-pruned-halt'")
            .fetch_one(&harness.pool)
            .await
            .expect("approvals");
    assert_eq!(approvals, 0, "the approval row was pruned");
    assert_eq!(
        decide(&harness, "pruned-halt", true)
            .await
            .expect("the halt marker on the Task identifies the request"),
        CoreOutcome::NeedsHumanCheck {
            reason: "worktree drifted before the decision".to_string()
        }
    );
    assert_eq!(
        status(&harness, "pruned-halt").await,
        EvolutionStatus::NeedsHumanCheck
    );
    assert_eq!(decided_rows(&harness, "pruned-halt").await, 0);
    let halts: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM task_events WHERE task_id = 'task' AND kind = 'evolution_needs_human_check'",
    )
    .fetch_one(&harness.pool)
    .await
    .expect("events");
    assert_eq!(halts, 1, "the halt completed once");
    let needs: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM evolution_audit WHERE request_id = 'pruned-halt' AND event = 'NeedsHumanCheck'",
    )
    .fetch_one(&harness.pool)
    .await
    .expect("audit");
    assert_eq!(needs, 1, "exactly one NeedsHumanCheck row");
}

#[tokio::test]
async fn core_pruned_approval_with_an_unrelated_task_halt_is_still_refused() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("other-halt", &harness.stable_commit, &[]),
    )
    .await;
    run(
        &harness,
        "other-halt",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await;
    sqlx::query("DELETE FROM approvals WHERE id = 'evolution-other-halt'")
        .execute(&harness.pool)
        .await
        .expect("prune approval");
    // The Task was halted for another reason: its newest event is not this request's halt.
    SqliteTaskLedger::new(harness.pool.clone())
        .commit_transition(TaskTransition {
            task_id: TaskId::new("task"),
            from: TaskStatus::WaitingApproval,
            to: TaskStatus::NeedsHumanCheck,
            event_kind: "operator_suspended".to_string(),
            event_payload: "{}".to_string(),
            outbox_event_id: "operator-suspended".to_string(),
            outbox_topic: "task.lifecycle".to_string(),
            timestamp_millis: 5,
        })
        .await
        .expect("suspend");
    assert!(
        harness
            .pipeline
            .decide(
                &RequestId::new("other-halt"),
                &harness.binding,
                true,
                "reviewer",
                &CancellationToken::new(),
            )
            .await
            .is_err(),
        "an unrelated halt on the Task is not this request's recovery"
    );
    assert_eq!(
        status(&harness, "other-halt").await,
        EvolutionStatus::AwaitingApproval
    );
    assert_eq!(decided_rows(&harness, "other-halt").await, 0);
}

#[tokio::test]
async fn core_run_records_failed_when_the_post_commit_worktree_cannot_be_read() {
    let harness = new_harness(hidden_gitfile_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("gone-after-commit", &harness.stable_commit, &[]),
    )
    .await;
    // The Worktree becomes unreadable between the commit and the snapshot: a status is
    // recorded so the request is never stuck in `Validating` without an approval.
    assert_eq!(
        run(
            &harness,
            "gone-after-commit",
            &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
        )
        .await,
        CoreOutcome::Failed {
            reason: "worktree state unreadable".to_string()
        }
    );
    assert_eq!(
        status(&harness, "gone-after-commit").await,
        EvolutionStatus::Failed
    );
}

#[tokio::test]
async fn core_post_gate_path_policy_rejects_a_forbidden_path_the_digest_did_not_see() {
    let harness = new_harness(fixed_digest_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("second-control", &harness.stable_commit, &[]),
    )
    .await;
    harness.gates.on_run(|gate: CoreGate, worktree: &Path| {
        if gate == CoreGate::Archcheck {
            write(
                &worktree.join("crates/octog-supervisor/src/lib.rs"),
                b"smuggled\n",
            );
        }
    });
    // The per-gate digest is stubbed equal, so only the post-gate policy re-check can
    // refuse the smuggled path, and it does so before any commit exists.
    let outcome = run(
        &harness,
        "second-control",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await;
    assert_eq!(
        outcome,
        CoreOutcome::Rejected {
            reason: "path policy violated after gates: crates/octog-supervisor/src/lib.rs"
                .to_string()
        }
    );
    assert_eq!(harness.gates.ran(), CoreGate::ALL.to_vec());
    assert!(matches!(
        audit(&harness, "second-control").await.last(),
        Some(EvolutionAuditEvent::ValidationFinished {
            gate: Some(gate),
            passed: false,
            detail: Some(detail),
        }) if gate == "core_commit"
            && detail == "path policy violated after gates: crates/octog-supervisor/src/lib.rs"
    ));
    assert_eq!(
        git(
            &harness.source,
            &["rev-parse", "refs/heads/evolution/second-control"]
        )
        .trim(),
        harness.stable_commit
    );
}

trait AwaitingExpect {
    fn expect_awaiting(self) -> CoreOutcome;
}

impl AwaitingExpect for CoreOutcome {
    fn expect_awaiting(self) -> CoreOutcome {
        assert!(
            matches!(self, CoreOutcome::AwaitingApproval { .. }),
            "{self:?}"
        );
        self
    }
}

/// Runs the four real cargo gates on the real repository; ignored by default because it
/// takes as long as the gates themselves.
#[tokio::test]
#[ignore = "runs the real cargo gates inside a worktree of this repository"]
async fn core_real_cargo_gates_pass_on_the_repository() {
    // The real checkout, not target/: the package sits at the workspace root.
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"));
    let data = tempfile::tempdir_in(std::env::temp_dir()).expect("data");
    let head = git(repository, &["rev-parse", "HEAD"]).trim().to_string();
    let port = GitCoreWorktree::new(repository.to_path_buf(), data.path().join("worktrees"));
    let worktree = port.create("real", &head).expect("create");
    port.apply_patch(
        &worktree,
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .expect("apply");
    let runner = CargoGateRunner::default();
    for gate in CoreGate::ALL {
        let result = runner
            .run(gate, &worktree, 3_600_000, CancellationToken::new())
            .await;
        assert_eq!(result, Ok(GateResult::Passed), "{gate}");
    }
    port.discard_changes(&worktree).expect("discard");
    port.remove(&worktree, "real").expect("remove");
}
#[tokio::test]
async fn core_run_retry_after_a_durable_grant_keeps_validating_as_the_resume_point() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("no-rewind", &harness.stable_commit, &[]),
    )
    .await;
    let patch = patch_adding(&format!("{RUNTIME_PREFIX}extra.rs"));
    run(&harness, "no-rewind", &patch).await;
    // The grant is recorded, then the gate's own transaction is lost: the request stays
    // `Validating`, the approval `requested` and the Task `WaitingApproval`.
    sqlx::query(
        "CREATE TRIGGER refuse_gate BEFORE UPDATE OF status ON approvals
         WHEN NEW.id = 'evolution-no-rewind' BEGIN SELECT RAISE(ABORT, 'injected'); END",
    )
    .execute(&harness.pool)
    .await
    .expect("install trigger");
    assert!(decide(&harness, "no-rewind", true).await.is_err());
    sqlx::query("DROP TRIGGER refuse_gate")
        .execute(&harness.pool)
        .await
        .expect("drop trigger");
    assert_eq!(
        status(&harness, "no-rewind").await,
        EvolutionStatus::Validating
    );
    assert_eq!(decided_rows(&harness, "no-rewind").await, 1);
    // A retried `run` must not adopt the approval and rewind the request to
    // `AwaitingApproval`: the durable grant is the resume point, reached through `decide`.
    assert!(matches!(
        harness
            .pipeline
            .run(
                &RequestId::new("no-rewind"),
                &patch,
                &harness.binding,
                &CancellationToken::new(),
            )
            .await,
        Err(EvolutionCoreError::Storage(StorageError::Conflict { .. }))
    ));
    assert_eq!(
        status(&harness, "no-rewind").await,
        EvolutionStatus::Validating
    );
    assert_eq!(task_status(&harness, "task").await, "waiting_approval");
    let approvals: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM approvals")
        .fetch_one(&harness.pool)
        .await
        .expect("approvals");
    assert_eq!(approvals, 1, "no second approval was requested");
    // The resume still works after the refused retry.
    assert!(matches!(
        decide(&harness, "no-rewind", true).await.expect("retry"),
        CoreOutcome::ResumePending { .. }
    ));
    assert_eq!(decided_rows(&harness, "no-rewind").await, 1);
}

#[tokio::test]
async fn core_waiting_halt_is_retried_after_a_lost_evolution_write() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("halt-retry", &harness.stable_commit, &[]),
    )
    .await;
    let CoreOutcome::AwaitingApproval { worktree, .. } = run(
        &harness,
        "halt-retry",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await
    else {
        panic!("expected AwaitingApproval");
    };
    git(
        &worktree,
        &["commit", "--allow-empty", "-qm", "drift", "--no-verify"],
    );
    // The Task transition commits, then the evolution write fails.
    sqlx::query(
        "CREATE TRIGGER refuse_halt BEFORE UPDATE OF status ON evolution_requests
         WHEN NEW.status = 'NeedsHumanCheck' AND NEW.request_id = 'halt-retry'
         BEGIN SELECT RAISE(ABORT, 'injected'); END",
    )
    .execute(&harness.pool)
    .await
    .expect("install trigger");
    assert!(decide(&harness, "halt-retry", true).await.is_err());
    assert_eq!(task_status(&harness, "task").await, "needs_human_check");
    assert_eq!(
        status(&harness, "halt-retry").await,
        EvolutionStatus::AwaitingApproval
    );
    sqlx::query("DROP TRIGGER refuse_halt")
        .execute(&harness.pool)
        .await
        .expect("drop trigger");
    // The retry recognizes its own halt on the Task and finishes the evolution write
    // without a second Task transition.
    assert_eq!(
        decide(&harness, "halt-retry", true).await.expect("retry"),
        CoreOutcome::NeedsHumanCheck {
            reason: "worktree drifted before the decision".to_string()
        }
    );
    assert_eq!(
        status(&harness, "halt-retry").await,
        EvolutionStatus::NeedsHumanCheck
    );
    let halts: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM task_events WHERE task_id = 'task' AND kind = 'evolution_needs_human_check'",
    )
    .fetch_one(&harness.pool)
    .await
    .expect("events");
    assert_eq!(halts, 1, "the Task transition ran once");
    assert_eq!(held_locks(&harness, "task").await, 0);
}

#[tokio::test]
async fn core_pruned_denial_halt_is_retried_after_a_lost_evolution_write() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("denied-retry", &harness.stable_commit, &[]),
    )
    .await;
    run(
        &harness,
        "denied-retry",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await;
    harness
        .evolution
        .record_status(
            &RequestId::new("denied-retry"),
            EvolutionStatus::AwaitingApproval,
            EvolutionTier::Core,
            &core_request("denied-retry", &harness.stable_commit, &[]).target,
            EvolutionStatus::Rejected,
            EvolutionAuditEvent::HumanDecided {
                granted: false,
                approver: "reviewer".to_string(),
                commit: None,
                task_id: Some("task".to_string()),
                attempt_id: Some("attempt".to_string()),
                snapshot_hash: None,
            },
            30,
        )
        .await
        .expect("record the refusal");
    sqlx::query("DELETE FROM approvals WHERE id = 'evolution-denied-retry'")
        .execute(&harness.pool)
        .await
        .expect("prune approval");
    sqlx::query(
        "CREATE TRIGGER refuse_halt BEFORE UPDATE OF status ON evolution_requests
         WHEN NEW.status = 'NeedsHumanCheck' AND NEW.request_id = 'denied-retry'
         BEGIN SELECT RAISE(ABORT, 'injected'); END",
    )
    .execute(&harness.pool)
    .await
    .expect("install trigger");
    assert!(decide(&harness, "denied-retry", false).await.is_err());
    assert_eq!(task_status(&harness, "task").await, "needs_human_check");
    sqlx::query("DROP TRIGGER refuse_halt")
        .execute(&harness.pool)
        .await
        .expect("drop trigger");
    // Before the fix this retry returned `Rejected` and left the request `Rejected` with
    // no halt on record for the Task that already moved.
    assert_eq!(
        decide(&harness, "denied-retry", false)
            .await
            .expect("retry"),
        CoreOutcome::NeedsHumanCheck {
            reason: "rejection recorded; approval row pruned".to_string()
        }
    );
    assert_eq!(
        status(&harness, "denied-retry").await,
        EvolutionStatus::NeedsHumanCheck
    );
    let halts: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM task_events WHERE task_id = 'task' AND kind = 'evolution_needs_human_check'",
    )
    .fetch_one(&harness.pool)
    .await
    .expect("events");
    assert_eq!(halts, 1);
    assert_eq!(decided_rows(&harness, "denied-retry").await, 1);
}

#[tokio::test]
async fn core_missing_worktree_before_the_decision_needs_a_human() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("gone-wt", &harness.stable_commit, &[]),
    )
    .await;
    let CoreOutcome::AwaitingApproval { worktree, .. } = run(
        &harness,
        "gone-wt",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await
    else {
        panic!("expected AwaitingApproval");
    };
    git(
        &harness.source,
        &[
            "worktree",
            "remove",
            "--force",
            worktree.to_str().expect("utf-8 path"),
        ],
    );
    assert_eq!(
        decide(&harness, "gone-wt", true).await.expect("halt"),
        CoreOutcome::NeedsHumanCheck {
            reason: "worktree missing before the decision".to_string()
        }
    );
    assert_eq!(
        status(&harness, "gone-wt").await,
        EvolutionStatus::NeedsHumanCheck
    );
    assert_eq!(task_status(&harness, "task").await, "needs_human_check");
    assert_eq!(decided_rows(&harness, "gone-wt").await, 0);
    assert_eq!(held_locks(&harness, "task").await, 0);
}

#[tokio::test]
async fn core_run_refuses_to_approve_a_worktree_edited_after_the_commit() {
    let port = late_edit_port();
    let harness = new_harness(port, vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("late-edit", &harness.stable_commit, &[]),
    )
    .await;
    // HEAD still matches the commit; the uncommitted edit is what must not be approved.
    assert_eq!(
        run(
            &harness,
            "late-edit",
            &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
        )
        .await,
        CoreOutcome::NeedsHumanCheck {
            reason: "worktree not clean after commit".to_string()
        }
    );
    assert_eq!(
        status(&harness, "late-edit").await,
        EvolutionStatus::NeedsHumanCheck
    );
    // Like every halt inside `run`, the request is recorded; the Task is the caller's.
    let approvals: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM approvals")
        .fetch_one(&harness.pool)
        .await
        .expect("approvals");
    assert_eq!(approvals, 0, "no approval was requested");
}

#[tokio::test]
async fn core_decision_persists_the_approved_snapshot_hash() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("hash-on-record", &harness.stable_commit, &[]),
    )
    .await;
    run(
        &harness,
        "hash-on-record",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await;
    let approved: String = sqlx::query_scalar(
        "SELECT snapshot_hash FROM approvals WHERE id = 'evolution-hash-on-record'",
    )
    .fetch_one(&harness.pool)
    .await
    .expect("approval");
    assert!(matches!(
        decide(&harness, "hash-on-record", true)
            .await
            .expect("grant"),
        CoreOutcome::ResumePending { .. }
    ));
    let recorded = audit(&harness, "hash-on-record")
        .await
        .into_iter()
        .find_map(|event| match event {
            EvolutionAuditEvent::HumanDecided { snapshot_hash, .. } => snapshot_hash,
            _ => None,
        })
        .expect("the decision row");
    assert_eq!(recorded, approved, "the decision carries the approved hash");
}

#[cfg(unix)]
#[tokio::test]
async fn core_gate_failure_keeps_its_rejection_when_the_digest_cannot_be_read() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("failed-unreadable", &harness.stable_commit, &[]),
    )
    .await;
    harness.gates.script(0, vec![Ok(GateResult::Failed)]);
    harness.gates.on_run(|_gate, worktree| {
        // The failed gate leaves a FIFO behind: the digest cannot read it.
        let path = worktree.join("docs/guide.md");
        fs::remove_file(&path).expect("remove");
        let status = Command::new("mkfifo").arg(&path).status().expect("mkfifo");
        assert!(status.success(), "mkfifo");
    });
    assert_eq!(
        run(
            &harness,
            "failed-unreadable",
            &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
        )
        .await,
        CoreOutcome::Rejected {
            reason: "gate failed".to_string()
        },
        "the known gate failure keeps its named rejection"
    );
    let events = audit(&harness, "failed-unreadable").await;
    assert!(matches!(
        events.last(),
        Some(EvolutionAuditEvent::ValidationFinished { passed: false, .. })
    ));
    assert_eq!(
        status(&harness, "failed-unreadable").await,
        EvolutionStatus::Rejected
    );
    assert_eq!(
        git(
            &worktree_path(&harness, "failed-unreadable"),
            &["status", "--porcelain=v1"]
        ),
        "",
        "the patch was discarded"
    );
}

#[tokio::test]
async fn core_cancelled_decision_records_nothing_before_the_first_write() {
    let harness = new_harness(real_port(), vec![RUNTIME_PREFIX.to_string()]).await;
    create(
        &harness,
        core_request("cancelled-decide", &harness.stable_commit, &[]),
    )
    .await;
    run(
        &harness,
        "cancelled-decide",
        &patch_adding(&format!("{RUNTIME_PREFIX}extra.rs")),
    )
    .await;
    let token = CancellationToken::new();
    token.cancel();
    assert!(
        harness
            .pipeline
            .decide(
                &RequestId::new("cancelled-decide"),
                &harness.binding,
                true,
                "reviewer",
                &token,
            )
            .await
            .is_err(),
        "cancellation is reported"
    );
    assert_eq!(decided_rows(&harness, "cancelled-decide").await, 0);
    assert_eq!(
        status(&harness, "cancelled-decide").await,
        EvolutionStatus::AwaitingApproval
    );
    assert_eq!(task_status(&harness, "task").await, "waiting_approval");
    // The opposite answer is still open.
    assert!(matches!(
        decide(&harness, "cancelled-decide", false)
            .await
            .expect("deny"),
        CoreOutcome::Rejected { .. }
    ));
    assert_eq!(decided_rows(&harness, "cancelled-decide").await, 1);
}

// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! The single place where concrete adapters are wired to the core (spec §3.2 item 6).
//!
//! `main.rs` may only name `contracts` and `bootstrap`; every construction order decision lives
//! here so there is exactly one file to read when asking "which Engine runs what?".
//!
//! Phase 1 statement: the registry holds the ACP presets this phase ships (Claude Code, Codex
//! CLI). Registration only builds configuration — no process is started until a Session is
//! created — so a host without `npx` still boots and fails at session time with the engine's own
//! diagnosis instead of refusing to start.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::adapters::agent_spec::AgentDirectory;
use crate::adapters::engines::acp::config::{AcpEngineConfig, RunDirectory, resolve_executable};
use crate::adapters::engines::acp::descriptor::{self, Resolution, UnresolvedReason};
use crate::adapters::engines::acp::readiness::{self, BridgeArtifact, Capability, Effect, Source};
use crate::adapters::engines::acp::worker::LocalWorkerLauncher;
use crate::adapters::engines::acp::{AcpEngine, plugin, preset};
use crate::adapters::engines::engine_selector::EngineSelector;
use crate::adapters::engines::llm::ModelProviderEngine;
use crate::adapters::engines::llm::config::{LlmEngineConfig, ProviderKind};
use crate::adapters::engines::registry::EngineCatalog;
use crate::adapters::gates::cargo::CargoGateRunner;
use crate::adapters::http::operation_review::{self, ReviewHost, ReviewSubmit};
use crate::adapters::http::{ProcessIdentity, ServiceRouter, TaskWatchdogEvent, TaskWatchdogFeed};
use crate::adapters::mcp::{McpServerSpec, McpToolProxy};
use crate::adapters::sandbox::{DockerSandboxAdapter, TokioSandboxCommandRunner};
use crate::adapters::signals::address::ValidatingResolver;
use crate::adapters::signals::directory::{DirectoryLimits, DirectorySourceConfig};
use crate::adapters::signals::feed::{FeedSource, FeedSourceConfig, ReqwestTransport};
use crate::adapters::skills::audit_repo::AuditRepo;
use crate::adapters::skills::catalog::SkillCatalog;
use crate::adapters::skills::store::LocalSkillFiles;
use crate::adapters::storage::readiness::FileReadinessEvidence;
use crate::adapters::storage::sqlite::approvals::SqliteApprovalRepository;
use crate::adapters::storage::sqlite::evolution::SqliteEvolutionRepository;
use crate::adapters::storage::sqlite::ledger::{
    SqliteOperationLedger, SqliteOutbox, SqliteStartupReconciliation, SqliteTaskLedger,
};
use crate::adapters::storage::sqlite::notices::SqliteNoticeRepository;
use crate::adapters::storage::sqlite::operation_reviews::SqliteOperationReviewRepository;
use crate::adapters::storage::sqlite::orchestration::{
    LocalProcessProbe, SqliteAgentInbox, SqliteParentWaitRepository, SqliteProcessStopEvidence,
    SqliteReviewSnapshotRepository, SqliteStandingAuthorizationStore, SqliteSubTaskRepository,
    SqliteWorktreeBaselineRepository, SqliteWorktreeRecordStore,
};
use crate::adapters::storage::sqlite::reconciliation::SqliteCandidates;
use crate::adapters::storage::sqlite::resource_locks::SqliteResourceLockRepository;
use crate::adapters::storage::sqlite::retention_orchestration::SqliteRetentionOrchestrationRepository;
use crate::adapters::storage::sqlite::signals::SqliteSignalRepository;
use crate::adapters::storage::sqlite::{migration_delta_after_second_run, open};
use crate::adapters::worktree::core::GitCoreWorktree;
use crate::adapters::worktree::git::{GitChildWorktrees, GitWorktreeAdapter};
use crate::adapters::worktree::snapshot::GitReviewSnapshots;
use crate::bootstrap::boot_identity::{BUILD_COMMIT, boot_id};
use crate::contracts::agent_spec::AgentSpecError;
use crate::contracts::errors::{AgentError, EngineError, StorageError};
use crate::contracts::events::DomainEvent;
use crate::contracts::harness::{PluginLoadResult, ReadinessReason, ReadinessStatus};
use crate::contracts::notices::NoticeRepository;
use crate::contracts::orchestration::{
    AgentResolver, ChildWorktrees, LaunchCommand, WorkerLauncher,
};
use crate::contracts::ports::{
    AgentSession, ExecutionEnginePort, PermissionHandler, SessionOptions, SessionRole,
    StartupReconciliation, ToolExecutor, ToolOperationLedger,
};
use crate::contracts::readiness::{ReadinessEvidence, release};
use crate::contracts::reconciliation::{CandidateSource, ExternalBinding, SideEffectVerifier};
use crate::kernel::permission::DenyAllTools;
use crate::kernel::policy::{NamedPolicy, NamedPolicyPermissionHandler};
use crate::kernel::routing::{EngineRouting, FallbackPolicy};
use crate::kernel::scoped_token::ScopedTokenManager;
use crate::kernel::tool_registry::InternalToolRegistry;
use crate::runtime::approval_control::ApprovalControl;
use crate::runtime::background_track::{BackgroundTrack, TaskRunner, TaskSpec};
use crate::runtime::evolution_core::{CorePipeline, CorePolicy, EvolutionMetrics};
use crate::runtime::evolution_skill::{Clock, SkillPipeline};
use crate::runtime::evolution_tool::{ToolLimits, ToolValidator};
use crate::runtime::interactive_track::InteractiveTrack;
use crate::runtime::notice_worker::{NoticeGate, NoticeMetrics};
use crate::runtime::operation_review_host::{OperationReviewHostError, OperationReviewHostService};
use crate::runtime::orchestration::{
    DEFAULT_ASK_TIMEOUT_MILLIS, Harnesses, OperatorGrant, OrchestrationPorts, SessionInfo,
    SubTaskOrchestrator, SystemToolRouter, register_sys_tools,
};
use crate::runtime::orchestrator::{
    Application, EngineSessionFactory, Orchestrator, SessionFactory,
};
use crate::runtime::outbox_publisher::OutboxPublisher;
use crate::runtime::reconciliation::{self, Bindings, ReviewSubmitter};
use crate::runtime::retention_orchestration_api::RetentionOrchestrationApi;
use crate::runtime::retention_orchestration_host::RetentionOrchestrationHostService;
use crate::runtime::retention_orchestration_http::TrustedHostAuthorizationExtractor;
use crate::runtime::review::ReviewCoordinator;
use crate::runtime::service_lifecycle::ServiceLifecycle;
use crate::runtime::service_lifecycle::StorageReadiness;
use crate::runtime::signal_monitor::{SignalMonitor, WatcherSource, WatcherTiming};
use crate::runtime::status_monitor::{RuntimeQueue, RuntimeStatusMonitor};
use crate::runtime::task_manager::TaskManager;
use crate::runtime::tool_ledger::LedgerBoundToolExecutor;
use crate::runtime::watchdog::TaskWatchdog;

use super::{Config, LlmSettings, SignalSourceSettings, config};

/// Only the declared aliases map to built-in sessions. Never accept a role or a
/// permission mode supplied as free text by an agent or a workspace plugin.
struct RunSession {
    preset: preset::AcpPreset,
    options: SessionOptions,
}

impl RunSession {
    fn compile(spec: &crate::contracts::agent_spec::AgentSpec, role: SessionRole) -> Option<Self> {
        let Resolution::Resolved(descriptor) =
            descriptor::resolve(&spec.executor.config.harness, &[])
        else {
            return None;
        };
        let preset = *preset::PRESETS
            .iter()
            .find(|p| p.engine_id == descriptor.id)?;
        let options = SessionOptions {
            role,
            permission_mode: preset.probe_mode(),
            ..SessionOptions::default()
        };
        options.validate().ok()?;
        Some(Self { preset, options })
    }
}

fn installed_bridge(preset: &preset::AcpPreset) -> Result<Vec<PathBuf>, ReadinessReason> {
    let missing = ReadinessReason::BinaryMissing;
    resolve_executable(preset.command).ok_or(missing)?;
    let cache = std::env::var_os("npm_config_cache")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or(missing)?;
    cached_bridge(&cache, preset)
}

fn cached_bridge(
    cache: &Path,
    preset: &preset::AcpPreset,
) -> Result<Vec<PathBuf>, ReadinessReason> {
    let missing = ReadinessReason::BinaryMissing;
    let (package, version) = readiness::pin(preset).map_err(|_| missing)?;
    let entries = std::fs::read_dir(cache.join("_npx")).map_err(|_| missing)?;
    let binary = package.rsplit('/').next().ok_or(missing)?;
    let mut failure = missing;
    let mut matches = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|_| ReadinessReason::AttestationFailed)?;
        if !entry
            .file_type()
            .map_err(|_| ReadinessReason::AttestationFailed)?
            .is_dir()
        {
            continue;
        }
        let modules = entry.path().join("node_modules");
        let shim = modules.join(".bin").join(binary);
        if resolve_executable(&shim.to_string_lossy()).is_none() {
            continue;
        }
        let manifest = readiness::package_manifest(&modules, package)?;
        let Ok(pkg) = serde_json::from_slice::<serde_json::Value>(&manifest) else {
            continue;
        };
        if pkg["name"] != package {
            continue;
        }
        let Some(found) = pkg["version"].as_str() else {
            continue;
        };
        if found == version {
            matches.push(modules);
            continue;
        }
        if let (Some(actual), Some(required)) = (release(found), release(version))
            && actual < required
        {
            failure = ReadinessReason::VersionTooLow;
        }
    }
    if matches.is_empty() {
        Err(failure)
    } else {
        Ok(matches)
    }
}

/// The declaration-only service never receives test credentials or starts workers.
fn unverified_harnesses() -> std::collections::BTreeMap<String, ReadinessStatus> {
    descriptor::readiness(&[])
        .into_iter()
        .map(|row| {
            let reason = preset::PRESETS
                .iter()
                .find(|p| row.harness_id.as_deref() == Some(p.engine_id))
                .map(|p| {
                    installed_bridge(p)
                        .err()
                        .unwrap_or(ReadinessReason::NeedsAuth)
                })
                .unwrap_or(ReadinessReason::BinaryMissing);
            (row.key, ReadinessStatus::NotReady(reason))
        })
        .collect()
}

fn configured_key(preset: &preset::AcpPreset) -> Option<(&'static str, &'static str)> {
    let (target, source) = preset.run_key()?;
    std::env::var(source)
        .ok()
        .filter(|key| !key.trim().is_empty())?;
    Some((target, source))
}

#[derive(Clone, Copy, Debug)]
enum ProbeFailure {
    Rejected(ReadinessReason),
    Transport,
}

impl From<AgentError> for ProbeFailure {
    fn from(error: AgentError) -> Self {
        match error {
            AgentError::Engine(EngineError::Admission(reason)) => Self::Rejected(reason),
            _ => Self::Transport,
        }
    }
}

/// Use an empty working directory without the user's goal, prompt or tool mounts.
/// Verify the brain before launching any process or exposing any credentials.
async fn probe_session(session: &RunSession) -> Result<bool, ProbeFailure> {
    let preset = &session.preset;
    let bundles = installed_bridge(preset).map_err(ProbeFailure::Rejected)?;
    let artifact = if session.options.role == SessionRole::Brain {
        Some(
            session
                .attested_artifact(&bundles)
                .map_err(ProbeFailure::Rejected)?,
        )
    } else {
        None
    };
    let key = configured_key(preset);
    if session.options.role == SessionRole::Worker && key.is_none() {
        return Err(ProbeFailure::Rejected(ReadinessReason::NeedsAuth));
    }
    let isolation = ProbeFailure::Rejected(ReadinessReason::IsolationUnsupported);
    let workdir = RunDirectory::create().map_err(|_| isolation)?;
    let mut options = session.options.clone();
    options.workdir = workdir.path().to_str().ok_or(isolation)?.to_owned();
    let mut config = match artifact {
        Some(artifact) => artifact
            .config(workdir.path())
            .map_err(ProbeFailure::Rejected)?,
        None => AcpEngineConfig::new(preset.command, workdir.path())
            .args(preset.args.iter().copied())
            .env("npm_config_cache"),
    };
    if let Some((target, source)) = key {
        config = config.env_as(target, source);
    }
    let engine =
        AcpEngine::new(preset.engine_id, config, Arc::new(DenyAllTools)).map_err(|_| isolation)?;
    let live = engine.create_session(options).await?;
    live.close().await?;
    // With a key configured the driver checks auth/status before handing back a session.
    Ok(key.is_some())
}

impl RunSession {
    fn attested_artifact(&self, bundles: &[PathBuf]) -> Result<BridgeArtifact, ReadinessReason> {
        let failed = ReadinessReason::AttestationFailed;
        let [modules] = bundles else {
            // Never choose the first directory from an ambiguous cache.
            return Err(failed);
        };
        if self.options.role != SessionRole::Brain {
            return Err(failed);
        }
        let data = match std::env::var(config::ENV_DATA_DIR) {
            Ok(value) if !value.trim().is_empty() => PathBuf::from(value),
            _ => config::default_data_dir().map_err(|_| failed)?,
        };
        let (_, version) = readiness::pin(&self.preset)?;
        let record = FileReadinessEvidence::new(data).read(self.preset.engine_id, version)?;
        let node = resolve_executable("node").ok_or(failed)?;
        let artifact = BridgeArtifact::resolve(&self.preset, modules, &node)?;
        artifact.check_digests(&record, || self.tool_surface())?;
        Ok(artifact)
    }

    fn tool_surface(&self) -> Result<String, ReadinessReason> {
        use crate::runtime::orchestration::tool_names;
        let registry = internal_tool_registry();
        let governed = registry
            .list()
            .into_iter()
            .map(|spec| {
                let name = spec.name.as_str();
                let effect = match name {
                    tool_names::SESSION_CREATE | tool_names::SESSION_SEND => Effect::Delegation,
                    tool_names::OS_SHELL | tool_names::CANCEL_TASK => Effect::Process,
                    tool_names::SESSION_GET_INFO | tool_names::SESSION_GET_HISTORY => {
                        Effect::ReadOnly
                    }
                    tool_names::READ_INBOX => Effect::StateMutation,
                    _ => return Err(ReadinessReason::AttestationFailed),
                };
                Ok(Capability { name, effect })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut groups = vec![(Source::Governed, governed.as_slice())];
        if self.options.mcp_servers.is_empty() {
            groups.push((Source::Mcp, &[]));
        }
        // Neither pinned bridge exposes a complete, stable enumeration of native,
        // lazy, plugin and delegation capabilities. Missing groups must fail closed.
        // A handshake snapshot or an inventory supplied by the record is untrusted.
        readiness::tool_surface_digest(&registry, &groups)
    }
}

/// Each alias has one result even when multiple peers share the same bridge.
/// This function can also be exercised independently on the acceptance host.
async fn probe_workers(
    directory: &AgentDirectory,
    probe: impl AsyncFn(&RunSession) -> Result<bool, ProbeFailure>,
) -> (Harnesses, Vec<&'static str>) {
    let mut rows = unverified_harnesses();
    let mut unavailable = Vec::new();
    let mut tested = std::collections::BTreeSet::new();
    for peer in directory.peers.values() {
        let key = &peer.executor.config.harness;
        let Some(worker) = RunSession::compile(peer, SessionRole::Worker) else {
            continue;
        };
        if !rows.contains_key(key) || !tested.insert(key) {
            continue;
        }
        let status = match probe(&worker).await {
            Ok(true) => ReadinessStatus::Ready,
            Ok(false) => ReadinessStatus::NotReady(ReadinessReason::NeedsAuth),
            Err(ProbeFailure::Rejected(reason)) => ReadinessStatus::NotReady(reason),
            Err(ProbeFailure::Transport) => {
                // No authenticated session was confirmed. Keep the conservative
                // preflight row and report the transport failure separately.
                unavailable.push(worker.preset.engine_id);
                continue;
            }
        };
        rows.insert(key.clone(), status);
    }
    (Harnesses::Run(rows), unavailable)
}

pub(super) enum RunFailure {
    Brain(&'static str, ReadinessReason),
    Transport(&'static str),
    NoWorker,
}

pub(super) struct RunReport {
    pub info: SessionInfo,
    pub failure: Option<RunFailure>,
    pub unavailable: Vec<&'static str>,
}

/// Refuse before opening the service, creating a task or starting a worker.
/// A bridge acknowledgement never substitutes for version-bound evidence.
async fn check_run(
    directory: &AgentDirectory,
) -> Result<(Harnesses, Vec<&'static str>), RunFailure> {
    let brain = RunSession::compile(&directory.spec, SessionRole::Brain).ok_or(
        RunFailure::Brain("unresolved", ReadinessReason::BinaryMissing),
    )?;
    let id = brain.preset.engine_id;
    let authenticated = probe_session(&brain).await.map_err(|reason| match reason {
        ProbeFailure::Rejected(reason) => RunFailure::Brain(id, reason),
        ProbeFailure::Transport => RunFailure::Transport(id),
    })?;
    if !authenticated {
        return Err(RunFailure::Brain(id, ReadinessReason::NeedsAuth));
    }
    Ok(probe_workers(directory, probe_session).await)
}

pub(super) fn run_preflight(root: &Path) -> Option<RunReport> {
    let directory = AgentDirectory::load(root).ok()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let (harnesses, unavailable, failure) = match runtime.block_on(check_run(&directory)) {
        Ok((harnesses, unavailable)) => (harnesses, unavailable, None),
        Err(reason) => (
            Harnesses::Run(unverified_harnesses()),
            Vec::new(),
            Some(reason),
        ),
    };
    let info = harnesses.session_info(&directory);
    let info = SessionInfo {
        brain_readiness: failure.is_none(),
        declared_package_harnesses: if failure.is_some() {
            harnesses.statuses().clone()
        } else {
            unverified_harnesses()
        },
        ..info
    };
    let failure = failure.or_else(|| {
        info.spawnable_agents
            .is_empty()
            .then_some(RunFailure::NoWorker)
    });
    Some(RunReport {
        info,
        failure,
        unavailable,
    })
}

/// One resolved harness row shown by `octog agents validate`.
pub(super) struct ReportedHarness {
    pub key: String,
    pub harness_id: String,
    pub status: ReadinessStatus,
}

/// Only the fields safe to display leave the validation path. In particular the report
/// never contains a prompt, a Skill body, launcher arguments or a raw plugin rejection.
pub(super) struct ValidationReport {
    pub name: String,
    pub version: u32,
    pub executor: String,
    pub peers: usize,
    pub harnesses: Vec<ReportedHarness>,
    pub skills: Vec<String>,
    pub quarantined: Vec<PathBuf>,
    pub errors: Vec<String>,
}

/// Assemble the read-only CLI checks independently of service configuration, storage,
/// process startup and the runtime lease (RFC 0006 sections 1.1 and 1.4).
pub(super) fn validate_agent_directory(
    root: &Path,
    cli_enabled: Vec<PathBuf>,
) -> anyhow::Result<ValidationReport> {
    let directory = AgentDirectory::load_located(root)
        .map_err(|(path, error)| validation_error(&path, error))?;
    let allowlisted = match std::env::var_os(config::ENV_SIGNAL_SOURCES_FILE) {
        Some(path) => config::agent_defaults_from_yaml_file(Some(&path))
            .map_err(|error| anyhow::anyhow!("{}: {error}", Path::new(&path).display()))?,
        None => Vec::new(),
    };
    let loaded = plugin::load(&plugin::PluginDiscovery {
        user_level_dir: config::user_plugin_dir(),
        cli_enabled,
        allowlisted,
    });
    let plugins = loaded.list();
    let quarantined = loaded
        .audit
        .into_iter()
        .filter(|row| row.result == PluginLoadResult::Quarantined)
        .map(|row| PathBuf::from(row.source_path).join(plugin::MANIFEST_FILE))
        .collect();

    let mut errors = Vec::new();
    let mut harnesses = Vec::new();
    let root_spec = std::iter::once((root.to_path_buf(), &directory.spec));
    let peers = directory
        .peers
        .iter()
        .map(|(name, spec)| (root.join("agents").join(name), spec));
    for (dir, spec) in root_spec.chain(peers) {
        let key = &spec.executor.config.harness;
        let missing = ReadinessStatus::NotReady(ReadinessReason::BinaryMissing);
        let (harness_id, status) = match descriptor::resolve(key, &plugins) {
            Resolution::Resolved(harness) => {
                let status = if resolve_executable(&harness.command).is_some() {
                    ReadinessStatus::Ready
                } else {
                    missing
                };
                (harness.id, status)
            }
            Resolution::Unresolved(UnresolvedReason::UnknownName) => {
                errors.push(format!(
                    "{}: executor.config.harness: unknown harness {key:?}",
                    dir.join("config.yaml").display()
                ));
                continue;
            }
        };
        harnesses.push(ReportedHarness {
            key: key.clone(),
            harness_id,
            status,
        });
    }

    let skills_dir = root.join("skills");
    let catalog = SkillCatalog::discover(&skills_dir)
        .map_err(|error| anyhow::anyhow!("{}: {}", skills_dir.display(), error.reason()))?;
    for rejected in catalog.rejected() {
        use crate::contracts::skills::SkillRejection;
        let mut path = PathBuf::from(&rejected.path);
        if !matches!(
            rejected.reason,
            SkillRejection::InvalidSlug | SkillRejection::LinkedSkillDir
        ) {
            path.push(crate::adapters::skills::catalog::SKILL_FILE);
        }
        errors.push(format!("{}: {}", path.display(), rejected.reason.as_str()));
    }
    Ok(ValidationReport {
        name: directory.spec.name,
        version: directory.spec.spec_version,
        executor: directory.spec.executor.kind,
        peers: directory.peers.len(),
        harnesses,
        skills: catalog.entries().iter().map(|s| s.slug.clone()).collect(),
        quarantined,
        errors,
    })
}

fn validation_error(file: &Path, error: AgentSpecError) -> anyhow::Error {
    let field_path = |path: String, field: String| {
        if path == "<root>" {
            field
        } else {
            format!("{path}.{field}")
        }
    };
    let detail = match error {
        AgentSpecError::UnknownField { path, field } => {
            format!("{}: unknown field", field_path(path, field))
        }
        AgentSpecError::MissingField { path, field } => {
            format!("{}: missing required field", field_path(path, field))
        }
        // A YAML parser diagnostic can contain source text. Only report the affected file.
        AgentSpecError::Directory { .. } if file.ends_with("config.yaml") => {
            "cannot read or parse agent YAML".to_string()
        }
        AgentSpecError::Directory { reason, .. } => reason,
        _ => error.to_string(),
    };
    anyhow::anyhow!("{}: {detail}", file.display())
}

/// The Core pipeline over the persistent SQLite adapters.
type CoreStack = CorePipeline<
    SqliteApprovalRepository,
    SqliteTaskLedger,
    SqliteResourceLockRepository,
    GitWorktreeAdapter,
    SqliteOperationLedger,
>;

/// Assembled runtime: the router plus the ids it can reach.
#[derive(Debug)]
pub struct Composition {
    router: Arc<EngineSelector>,
    engine_ids: Vec<String>,
    routing: EngineRouting,
    fallback: FallbackPolicy,
    /// Receiver of the fallback event stream. Phase 3 replaces this with the real bus, but
    /// the wiring stays here: a consumer that drops the receiver only loses events, it never
    /// blocks Session creation (the sink is best-effort by design).
    events: mpsc::Receiver<DomainEvent>,
    task_ledger: Option<SqliteTaskLedger>,
    approval_control: Option<ApprovalControl<SqliteApprovalRepository, SqliteTaskLedger>>,
    operation_ledger: Option<SqliteOperationLedger>,
    outbox: Option<SqliteOutbox>,
    reconciliation: Option<SqliteStartupReconciliation>,
    task_manager: Option<TaskManager>,
    monitoring: Option<Arc<RuntimeStatusMonitor<SqliteTaskLedger, SqliteResourceLockRepository>>>,
    watchdog: Option<Arc<TaskWatchdog>>,
    watchdog_feed: Option<TaskWatchdogFeed>,
    health: Option<Arc<StorageReadiness>>,
    service: Option<ServiceLifecycle>,
    operation_review_host: Option<Arc<OperationReviewHostService>>,
    signal_monitor: Option<Arc<SignalMonitor>>,
    notice_repository: Option<Arc<SqliteNoticeRepository>>,
    notice_metrics: Option<Arc<NoticeMetrics>>,
    evolution_repository: Option<Arc<SqliteEvolutionRepository>>,
    evolution_skill: Option<Arc<SkillPipeline>>,
    /// Phase 21 Tool validator. The only place the Docker Sandbox adapter is assembled
    /// (spec section 17.6, RFC 0268 v2), and only when `evolution` is configured.
    evolution_tool: Option<Arc<ToolValidator>>,
    /// Phase 21 Core core-change pipeline, assembled only when `evolution` is configured.
    evolution_core: Option<Arc<CoreStack>>,
    /// Phase 23-A internal application entry; present when persistence was wired.
    application: Option<Arc<Application>>,
    /// Phase 23-A runtime-wide permission policy used by every Engine.
    tool_permission: Option<PermissionHandle>,
    /// Phase 23-A ledger-bound governed tool executor.
    tool_executor: Option<ToolExecutorHandle>,
    /// Phase 23-C review coordinator over immutable snapshots (C-13 / C-15); present only
    /// inside a build-time workspace checkout, which is where snapshots can be taken.
    review: Option<ReviewCoordinatorHandle>,
}

/// Debug wrapper for the review coordinator over the concrete SQLite and Git adapters.
pub struct ReviewCoordinatorHandle(
    Arc<
        ReviewCoordinator<
            GitReviewSnapshots,
            crate::adapters::storage::sqlite::orchestration::SqliteReviewSnapshotRepository,
        >,
    >,
);

impl std::fmt::Debug for ReviewCoordinatorHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ReviewCoordinator")
    }
}

/// Debug wrapper for a trait-object permission handler.
pub struct PermissionHandle(Arc<dyn PermissionHandler>);

impl std::fmt::Debug for PermissionHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PermissionHandler")
    }
}

/// Debug wrapper for a trait-object tool executor.
pub struct ToolExecutorHandle(Arc<dyn ToolExecutor>);

impl std::fmt::Debug for ToolExecutorHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ToolExecutor")
    }
}

/// Programmatic Phase 23-A tool governance configuration.
///
/// Phase 23-A has no YAML policy compilation yet (that is P23-B), so policies and upstream MCP
/// servers are supplied programmatically. An empty configuration preserves the fail-closed
/// behaviour: every tool call is denied.
#[derive(Debug, Clone, Default)]
pub struct ToolGovernance {
    policies: Vec<NamedPolicy>,
    mcp_servers: Vec<McpServerSpec>,
    verifier_registry: VerifierRegistry,
    verifier_bindings: Vec<(String, String)>,
}

#[derive(Clone, Default)]
struct VerifierRegistry(Vec<(String, Arc<dyn SideEffectVerifier>)>);

impl std::fmt::Debug for VerifierRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifierRegistry")
            .field("count", &self.0.len())
            .finish()
    }
}

struct SystemReviews {
    repository: Arc<SqliteOperationReviewRepository>,
    bindings: Bindings,
}

#[async_trait::async_trait]
impl ReviewSubmitter for SystemReviews {
    async fn submit(
        &self,
        binding: ExternalBinding,
        review: crate::contracts::ports::OperationReviewRequest,
    ) -> Result<(), OperationReviewHostError> {
        let (_, reader) = self
            .bindings
            .get(&binding.candidate.tool_name)
            .filter(|(id, _)| review.reviewer == format!("system:{id}"))
            .ok_or_else(|| StorageError::OperationReviewRejected {
                reason: "unbound verifier".into(),
            })?;
        // Only consult the preloaded attestation under the write lock. The async
        // external lookup has already finished and cannot be invoked by storage.
        let reader = reader.clone();
        let repository = self
            .repository
            .for_candidate(binding.candidate.clone(), move || {
                reader.binding(&binding.candidate).as_ref() == Some(&binding)
            });
        OperationReviewHostService::new(Arc::new(repository))
            .submit(review)
            .await
    }
}

impl ToolGovernance {
    /// Creates an empty governance configuration (deny all tools).
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds one named allow policy.
    pub fn with_policy(mut self, policy: NamedPolicy) -> Self {
        self.policies.push(policy);
        self
    }

    /// Adds one upstream MCP stdio server reachable through the governed proxy.
    pub fn with_mcp_server(mut self, spec: McpServerSpec) -> Self {
        self.mcp_servers.push(spec);
        self
    }

    /// Registers a trusted read-only implementation. Registration alone permits no lookup.
    pub fn with_verifier(
        mut self,
        id: impl Into<String>,
        verifier: Arc<dyn SideEffectVerifier>,
    ) -> Self {
        self.verifier_registry.0.push((id.into(), verifier));
        self
    }

    /// Grants one normalized tool a startup lookup through a named verifier.
    /// No wildcards or implicit fallback to a different verifier are permitted.
    pub fn with_verifier_binding(mut self, tool: impl Into<String>, id: impl Into<String>) -> Self {
        self.verifier_bindings.push((tool.into(), id.into()));
        self
    }

    fn resolve_verifiers(&self) -> Result<Bindings, StorageError> {
        let invalid = || StorageError::InvalidConfiguration {
            reason: "invalid, duplicate or unresolved operation verifier binding".into(),
        };
        let mut registry = std::collections::BTreeMap::new();
        for (id, reader) in &self.verifier_registry.0 {
            if id.is_empty()
                || id.len() > 128
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                || registry.insert(id, reader).is_some()
            {
                return Err(invalid());
            }
        }
        let mut bindings = Bindings::new();
        for (tool, id) in &self.verifier_bindings {
            let reader = registry.get(id).ok_or_else(invalid)?;
            if tool.is_empty()
                || tool.len() > 512
                || tool.contains('*')
                || tool.contains(char::is_whitespace)
                || tool.contains(char::is_control)
                || crate::kernel::tool_name::normalize_tool_call(Some(tool), None).is_err()
                || bindings
                    .insert(tool.clone(), (id.clone(), Arc::clone(reader)))
                    .is_some()
            {
                return Err(invalid());
            }
        }
        Ok(bindings)
    }

    /// Configured named policies.
    pub fn policies(&self) -> &[NamedPolicy] {
        &self.policies
    }

    /// Configured upstream MCP servers.
    pub fn mcp_servers(&self) -> &[McpServerSpec] {
        &self.mcp_servers
    }
}

/// Identity `/healthz` reports (RFC 0269 §1). The boot identity is the process-wide one drawn on
/// first use; `main` refuses to start when it cannot be drawn, so `unknown` here is unreachable
/// in the service and only names the case for library callers.
fn process_identity() -> ProcessIdentity {
    ProcessIdentity {
        version: crate::VERSION,
        commit: BUILD_COMMIT,
        boot_id: boot_id().unwrap_or("unknown"),
    }
}

impl Composition {
    /// Router for creating Sessions.
    pub fn router(&self) -> &EngineSelector {
        self.router.as_ref()
    }

    /// Ids of the registered Engines, sorted.
    pub fn engine_ids(&self) -> &[String] {
        &self.engine_ids
    }

    /// Routing table the runtime was assembled with.
    pub fn routing(&self) -> &EngineRouting {
        &self.routing
    }

    /// Fallback policy the runtime was assembled with.
    pub fn fallback(&self) -> &FallbackPolicy {
        &self.fallback
    }

    /// Receiver of the fallback event stream.
    pub fn events(&mut self) -> &mut mpsc::Receiver<DomainEvent> {
        &mut self.events
    }

    /// Durable Task ledger, when persistence was wired.
    pub fn task_ledger(&self) -> Option<&SqliteTaskLedger> {
        self.task_ledger.as_ref()
    }

    /// The persistent approval gate for agent turns, independent of the Core pipeline.
    pub fn approval_control(
        &self,
    ) -> Option<&ApprovalControl<SqliteApprovalRepository, SqliteTaskLedger>> {
        self.approval_control.as_ref()
    }

    /// Durable operations ledger, when persistence was wired.
    pub fn operation_ledger(&self) -> Option<&SqliteOperationLedger> {
        self.operation_ledger.as_ref()
    }

    /// Durable outbox, when persistence was wired.
    pub fn outbox(&self) -> Option<&SqliteOutbox> {
        self.outbox.as_ref()
    }

    /// Startup reconciler, when persistence was wired.
    pub fn reconciliation(&self) -> Option<&SqliteStartupReconciliation> {
        self.reconciliation.as_ref()
    }

    /// Runtime task management API, when persistence was wired.
    pub fn task_manager(&self) -> Option<&TaskManager> {
        self.task_manager.as_ref()
    }

    /// Runtime status monitoring API, when persistence was wired.
    pub fn monitoring(
        &self,
    ) -> Option<&Arc<RuntimeStatusMonitor<SqliteTaskLedger, SqliteResourceLockRepository>>> {
        self.monitoring.as_ref()
    }

    /// Task Watchdog, when persistence was wired.
    pub fn watchdog(&self) -> Option<&Arc<TaskWatchdog>> {
        self.watchdog.as_ref()
    }

    /// Fan-out that carries Watchdog timeouts to the Task Watchdog SSE route.
    pub fn watchdog_feed(&self) -> Option<&TaskWatchdogFeed> {
        self.watchdog_feed.as_ref()
    }

    /// Phase 7 storage readiness, when persistence was wired.
    pub fn health(&self) -> Option<&Arc<StorageReadiness>> {
        self.health.as_ref()
    }

    /// Phase 7 service lifecycle, when persistence was wired.
    ///
    /// Hands the lifecycle out by value: its background tasks (Watchdog, Outbox publisher) are
    /// `FnOnce`, so a clone would silently run the service without them. It can be taken once.
    pub fn service(&mut self) -> Option<ServiceLifecycle> {
        self.service.take()
    }

    /// Phase 9 trusted-host Operation Review service, when persistence was wired.
    pub fn operation_review_host(&self) -> Option<&Arc<OperationReviewHostService>> {
        self.operation_review_host.as_ref()
    }

    /// Phase 19 signal watcher, present only when at least one source is configured.
    pub fn signal_monitor(&self) -> Option<&Arc<SignalMonitor>> {
        self.signal_monitor.as_ref()
    }

    /// Phase 20 notice ledger, present when persistence is wired.
    pub fn notice_repository(&self) -> Option<&Arc<SqliteNoticeRepository>> {
        self.notice_repository.as_ref()
    }

    /// Phase 20 sanitized notice metrics, present when persistence is wired.
    pub fn notice_metrics(&self) -> Option<&Arc<NoticeMetrics>> {
        self.notice_metrics.as_ref()
    }

    /// Phase 21 append-only evolution ledger, present when persistence is wired.
    pub fn evolution_repository(&self) -> Option<&Arc<SqliteEvolutionRepository>> {
        self.evolution_repository.as_ref()
    }

    /// Phase 21 Skill Tier pipeline, present when persistence and `evolution` are wired.
    /// Core is not assembled in this phase.
    pub fn evolution_skill(&self) -> Option<&Arc<SkillPipeline>> {
        self.evolution_skill.as_ref()
    }

    /// Phase 21 Tool offline tool validation pipeline, present when `evolution` is configured.
    pub fn evolution_tool(&self) -> Option<&Arc<ToolValidator>> {
        self.evolution_tool.as_ref()
    }

    /// Phase 21 Core core-change pipeline, present when `evolution` is configured.
    pub fn evolution_core(&self) -> Option<&Arc<CoreStack>> {
        self.evolution_core.as_ref()
    }

    /// Sanitized evolution counters of the Core pipeline (`evolution_requests_total`,
    /// `evolution_gate_failures_total`); `None` without `evolution`.
    pub fn evolution_metrics(&self) -> Option<&Arc<EvolutionMetrics>> {
        self.evolution_core
            .as_ref()
            .map(|pipeline| pipeline.metrics())
    }

    /// Phase 23-A internal application entry, present when persistence was wired.
    pub fn application(&self) -> Option<&Arc<Application>> {
        self.application.as_ref()
    }

    /// Phase 23-A governed Orchestrator, present when persistence was wired.
    pub fn orchestrator(&self) -> Option<&Arc<Orchestrator>> {
        self.application
            .as_ref()
            .map(|application| application.orchestrator())
    }

    /// Phase 23-A runtime-wide permission policy, present when persistence was wired.
    pub fn tool_permission(&self) -> Option<&Arc<dyn PermissionHandler>> {
        self.tool_permission.as_ref().map(|handle| &handle.0)
    }

    /// Phase 23-A governed tool executor, present when persistence was wired.
    pub fn tool_executor(&self) -> Option<&Arc<dyn ToolExecutor>> {
        self.tool_executor.as_ref().map(|handle| &handle.0)
    }

    /// The Phase 23-C review coordinator (C-13 / C-15), when a workspace checkout is available.
    pub fn review_coordinator(
        &self,
    ) -> Option<
        &Arc<
            ReviewCoordinator<
                GitReviewSnapshots,
                crate::adapters::storage::sqlite::orchestration::SqliteReviewSnapshotRepository,
            >,
        >,
    > {
        self.review.as_ref().map(|handle| &handle.0)
    }
}

/// Builds the runtime from configuration.
pub fn build(config: &Config) -> Composition {
    build_with_registry(config, build_registry(config))
}

fn build_with_registry(config: &Config, registry: EngineCatalog) -> Composition {
    let routing = config.routing().clone();
    let fallback = config.fallback().clone();
    let engine_ids = registry.ids().into_iter().map(str::to_string).collect();
    let (event_tx, event_rx) = mpsc::channel::<DomainEvent>(64);
    let router = Arc::new(
        EngineSelector::new(Arc::new(registry), routing.clone(), fallback.clone())
            .with_event_sink(event_tx),
    );
    Composition {
        router,
        engine_ids,
        routing,
        fallback,
        events: event_rx,
        task_ledger: None,
        approval_control: None,
        operation_ledger: None,
        outbox: None,
        reconciliation: None,
        task_manager: None,
        monitoring: None,
        watchdog: None,
        watchdog_feed: None,
        health: None,
        service: None,
        operation_review_host: None,
        signal_monitor: None,
        notice_repository: None,
        notice_metrics: None,
        evolution_repository: None,
        evolution_skill: None,
        evolution_tool: None,
        evolution_core: None,
        application: None,
        tool_permission: None,
        tool_executor: None,
        review: None,
    }
}

/// Builds the runtime with durable persistence and runs startup reconciliation.
///
/// This is the only assembly point that touches the storage adapters. A reconciliation failure
/// fails startup fail-closed (spec §12).
pub async fn build_persistent(
    config: &Config,
) -> Result<
    (
        Composition,
        std::sync::Arc<crate::runtime::outbox_publisher::OutboxPublisher>,
    ),
    crate::contracts::errors::StorageError,
> {
    build_persistent_with_governance(config, ToolGovernance::default()).await
}

/// Builds the persistent runtime with programmatic Phase 23-A tool governance.
///
/// With an empty [`ToolGovernance`] this is identical to [`build_persistent`]: every tool call is
/// denied (fail-closed).
pub async fn build_persistent_with_governance(
    config: &Config,
    governance: ToolGovernance,
) -> Result<
    (
        Composition,
        std::sync::Arc<crate::runtime::outbox_publisher::OutboxPublisher>,
    ),
    crate::contracts::errors::StorageError,
> {
    build_persistent_with_registry(config, None, governance, None, None).await
}

/// Supplies a trusted per-request authorization and evidence policy for operation review only.
///
/// Hosts must authenticate the caller and authorize the exact operation. Other routes retain
/// their existing policies. The default binary never supplies this capability.
pub async fn build_persistent_with_review_host(
    config: &Config,
    governance: ToolGovernance,
    host: Arc<dyn ReviewHost>,
) -> Result<(Composition, Arc<OutboxPublisher>), StorageError> {
    build_persistent_with_registry(config, None, governance, None, Some(host)).await
}

/// Builds the persistent runtime with an explicit Core source checkout.
///
/// `None` selects the build-time workspace (the production default). The override exists for
/// the composition tests and diagnostics only; it is not a configuration surface.
pub async fn build_persistent_with_core_source(
    config: &Config,
    core_source_override: Option<&Path>,
) -> Result<
    (
        Composition,
        std::sync::Arc<crate::runtime::outbox_publisher::OutboxPublisher>,
    ),
    crate::contracts::errors::StorageError,
> {
    build_persistent_with_registry(
        config,
        None,
        ToolGovernance::default(),
        core_source_override,
        None,
    )
    .await
}

/// The ``evolution.core`` inputs once validated: the policy, the resolved primary checkout
/// and the Worktree root. `None` when `evolution` is absent.
struct CoreInputs {
    policy: CorePolicy,
    source: PathBuf,
    worktree_root: PathBuf,
}

/// Validates the Core configuration and source checkout before anything persistent happens.
///
/// Enforcement point: an invalid policy, a missing checkout or a checkout whose `.git` is
/// not a directory (a linked Worktree keeps a `.git` file and its metadata in the common
/// directory, which the Worktree adapter does not read), or one Git does not recognize as
/// a checkout root (an empty `.git` directory passes the directory check), fails with a
/// configuration error that never carries the absolute path. Git itself not being runnable, or
/// the working directory being unresolvable, is an environment failure: it fails with a
/// precondition error (exit code 1) rather than blaming the configuration.
fn preflight_core(
    config: &Config,
    core_source_override: Option<&Path>,
) -> Result<Option<CoreInputs>, crate::contracts::errors::StorageError> {
    preflight_core_with(
        config,
        core_source_override,
        crate::adapters::worktree::git::git_output_classified,
    )
}

fn preflight_core_with(
    config: &Config,
    core_source_override: Option<&Path>,
    git_query: fn(
        &Path,
        &[&str],
    ) -> Result<String, crate::adapters::worktree::git::GitCommandError>,
) -> Result<Option<CoreInputs>, crate::contracts::errors::StorageError> {
    let Some(evolution) = config.evolution() else {
        return Ok(None);
    };
    fn invalid(reason: impl Into<String>) -> crate::contracts::errors::StorageError {
        crate::contracts::errors::StorageError::InvalidConfiguration {
            reason: reason.into(),
        }
    }
    fn environment(reason: impl Into<String>) -> crate::contracts::errors::StorageError {
        crate::contracts::errors::StorageError::PreconditionFailed {
            reason: reason.into(),
        }
    }
    let core = evolution.core();
    // `CorePolicy::new` refuses a parent component (`../x`) that the config loader lets
    // through, so its error is a typed one, never a panic.
    let policy = CorePolicy::new(
        core.allowed_paths().to_vec(),
        core.gate_timeout_millis(),
        core.worktree_retention_millis(),
    )
    .map_err(|error| invalid(error.to_string()))?;
    // Both adapters hand this root to `git -C <source>`, and Git reads a relative path
    // against the source checkout, not against the Runtime's working directory: a relative
    // `data` would create the checkout inside the source repository. The root therefore
    // reaches the adapters absolute only.
    let worktree_root = std::env::current_dir()
        .map(|cwd| cwd.join(config.data_dir()))
        .map_err(|_| {
            environment(
                "evolution cannot resolve the data directory: the working directory is not available",
            )
        })?
        .join(evolution.worktree_root());
    // The package sits at the workspace root, so the manifest directory is the workspace this
    // binary was built from.
    let source = core_source_override
        .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from);
    // The adapters receive the resolved directory, never a path with `..`.
    let root = std::fs::canonicalize(&source).map_err(|_| {
        invalid(
            "evolution requires a Git source checkout at the build-time workspace; \
                     see docs/DEPLOYMENT.md",
        )
    })?;
    if !root.join(".git").is_dir() {
        return Err(invalid(
            "evolution requires a primary Git checkout (.git directory) at the \
                     build-time workspace; linked worktrees are not supported; see \
                     docs/DEPLOYMENT.md",
        ));
    }
    // Git's own view of the checkout: an empty `.git` directory passes the check above,
    // and reconciliation would run before the first Worktree operation notices. The
    // command runs with the adapter's isolated environment; the error text names neither
    // directory.
    let git_checkout = || -> Result<(), crate::contracts::errors::StorageError> {
        let toplevel =
            git_query(&root, &["rev-parse", "--show-toplevel"]).map_err(checkout_query_error)?;
        let toplevel =
            std::fs::canonicalize(record_value(&toplevel)).map_err(|_| checkout_error())?;

        if toplevel != root {
            return Err(checkout_error());
        }
        let git_dir =
            git_query(&root, &["rev-parse", "--absolute-git-dir"]).map_err(checkout_query_error)?;
        let git_dir =
            std::fs::canonicalize(record_value(&git_dir)).map_err(|_| checkout_error())?;

        if git_dir != root.join(".git") {
            return Err(checkout_error());
        }
        Ok(())
    };
    git_checkout()?;
    Ok(Some(CoreInputs {
        policy,
        source: root,
        worktree_root,
    }))
}

/// One output record of `rev-parse` without its line terminator. Only the terminator is
/// removed: a checkout whose directory name ends in a space is valid and must resolve.
fn record_value(output: &str) -> &str {
    // Git terminates the record with LF on every supported platform; only Windows Git may
    // emit CRLF. A name that itself ends in a carriage return is valid on Unix, so the CR
    // is removed only together with the LF there.
    let line = output.strip_suffix('\n').unwrap_or(output);
    if cfg!(windows) {
        line.strip_suffix('\r').unwrap_or(line)
    } else {
        line
    }
}

/// Classifies one failed `rev-parse`: Git that cannot run is an environment failure (exit code
/// 1); Git that ran and rejected the directory says the configured source is not a checkout
/// (exit code 2).
fn checkout_query_error(
    error: crate::adapters::worktree::git::GitCommandError,
) -> crate::contracts::errors::StorageError {
    match error {
        crate::adapters::worktree::git::GitCommandError::NotRunnable(_) => {
            crate::contracts::errors::StorageError::PreconditionFailed {
                reason: "git cannot be run against the evolution source checkout; Git must be \
                         installed and executable; see docs/DEPLOYMENT.md"
                    .to_string(),
            }
        }
        crate::adapters::worktree::git::GitCommandError::Exited { .. } => checkout_error(),
    }
}

fn checkout_error() -> crate::contracts::errors::StorageError {
    crate::contracts::errors::StorageError::InvalidConfiguration {
        reason: "evolution requires a primary Git checkout (.git directory) at the \
                 build-time workspace that Git recognizes as the repository root; linked \
                 worktrees are not supported; see docs/DEPLOYMENT.md"
            .to_string(),
    }
}

async fn build_persistent_with_registry(
    config: &Config,
    registry: Option<EngineCatalog>,
    governance: ToolGovernance,
    core_source_override: Option<&Path>,
    review_host: Option<Arc<dyn ReviewHost>>,
) -> Result<
    (
        Composition,
        std::sync::Arc<crate::runtime::outbox_publisher::OutboxPublisher>,
    ),
    crate::contracts::errors::StorageError,
> {
    config.notification_policy().validate().map_err(|error| {
        crate::contracts::errors::StorageError::InvalidConfiguration {
            reason: format!(
                "invalid quiet gate configuration: {}: {}",
                error.field(),
                error.reason()
            ),
        }
    })?;
    let signal_sources = build_signal_sources(config)?;
    let signal_timing = WatcherTiming::new(config.signal_poll_interval()).map_err(|error| {
        crate::contracts::errors::StorageError::InvalidConfiguration {
            reason: error.to_string(),
        }
    })?;
    std::fs::create_dir_all(config.data_dir()).map_err(|error| {
        crate::contracts::errors::StorageError::Unavailable {
            reason: error.to_string(),
        }
    })?;
    // The Core preflight runs before the ledger is opened: a missing or unusable checkout
    // must fail startup before migration or reconciliation changes any persisted Task or
    // approval (reconciliation prunes approvals of Tasks it suspends).
    let core_inputs = preflight_core(config, core_source_override)?;
    let bindings = governance.resolve_verifiers()?;
    let directory = config
        .agent_dir()
        .map(AgentDirectory::load)
        .transpose()
        .map_err(|_| StorageError::InvalidConfiguration {
            reason: "invalid agent directory; check it with octog agents validate".to_string(),
        })?;
    let timeouts = agent_wait_timeouts(
        directory
            .as_ref()
            .and_then(|dir| dir.spec.guardrails.ask_timeout),
    )?;
    let pool = open(&config.database_path()).await?;
    migration_delta_after_second_run(&pool).await?;
    let reconciliation = SqliteStartupReconciliation::new(pool.clone());
    reconciliation.startup_reconciliation().await?;
    // Recovery commits independently. No verifier runs until the original service
    // starts, and no database transaction is held while consulting an external reader.
    let candidates = if bindings.is_empty() {
        Vec::new()
    } else {
        let tools = bindings.keys().cloned().collect::<Vec<_>>();
        match SqliteCandidates(pool.clone())
            .candidates(&tools, reconciliation::MAX_LOOKUPS)
            .await
        {
            Ok(snapshot) => snapshot,
            Err(_) => {
                tracing::warn!("operation review snapshot unavailable; leaving tasks suspended");
                Vec::new()
            }
        }
    };
    let permission_handler: Arc<dyn PermissionHandler> = Arc::new(
        NamedPolicyPermissionHandler::new(governance.policies().to_vec()),
    );
    let operation_ledger = SqliteOperationLedger::new(pool.clone());
    // Use the same validated declaration and launcher descriptors for D7 and dispatch.
    let commands = harness_launch_commands(config);
    let root_vendor = directory.as_ref().and_then(|agent| {
        commands
            .iter()
            .find(|(id, _)| id == &agent.spec.executor.config.harness)
            .and_then(|(_, command)| command.vendor.clone())
    });
    // The `sys_*` orchestration tools sit upstream of the governed executor (RFC 0006 §2.5
    // item 5): every call still passes the PermissionHandler and gets its `Executing` row
    // before the orchestrator runs. The router forwards every other tool to the MCP proxy.
    let orchestration =
        build_orchestration(config, &pool, core_inputs.as_ref(), directory, commands)
            .with_declared_package_harnesses(unverified_harnesses())
            .with_ask_timeout_millis(timeouts.parent_millis);
    let upstream = Arc::new(SystemToolRouter::new(
        Arc::new(orchestration),
        Arc::new(McpToolProxy::new(governance.mcp_servers().to_vec())),
    ));
    let governed_executor: Arc<dyn ToolExecutor> = Arc::new(LedgerBoundToolExecutor::new(
        permission_handler.clone(),
        Arc::new(operation_ledger.clone()) as Arc<dyn ToolOperationLedger>,
        upstream,
    ));
    let registry = match registry {
        Some(registry) => registry,
        None => build_registry_with(
            config,
            permission_handler.clone(),
            governed_executor.clone(),
            Some(Arc::new(operation_ledger.clone())),
        ),
    };
    let mut composition = build_with_registry(config, registry);
    let notice_repository = Arc::new(SqliteNoticeRepository::new(pool.clone()));
    let evolution_repository = Arc::new(SqliteEvolutionRepository::new(pool.clone()));
    let evolution_skill = match config.evolution() {
        Some(evolution) => {
            // Every evolution configuration failure exits with the same code as Tool/Core.
            let precondition = |error: crate::contracts::evolution_skill::SkillFileError| {
                crate::contracts::errors::StorageError::InvalidConfiguration {
                    reason: error.to_string(),
                }
            };
            // `evolution` paths are stored relative to `data_dir` (RFC 0268 section 6).
            let data_dir = config.data_dir();
            let skills_dir = data_dir.join(evolution.skills_dir());
            let audit_dir = data_dir.join(evolution.audit_repo_dir());
            let audit_repo = AuditRepo::new(data_dir, &audit_dir).map_err(precondition)?;
            let files = LocalSkillFiles::new(skills_dir, audit_repo).map_err(precondition)?;
            Some(Arc::new(SkillPipeline::new(
                evolution_repository.clone(),
                Arc::new(files),
            )))
        }
        None => None,
    };
    // `evolution` paths are stored relative to `data_dir` (RFC 0268 section 6). This is the
    // only assembly of the Docker Sandbox adapter; without `evolution` nothing Tool exists.
    let evolution_tool = config.evolution().map(|evolution| {
        let tool = evolution.tool();
        Arc::new(
            ToolValidator::new(
                evolution_repository.clone(),
                Arc::new(DockerSandboxAdapter::new(TokioSandboxCommandRunner)),
                config.data_dir(),
                ToolLimits::new(
                    tool.cpu_count(),
                    tool.memory_bytes(),
                    tool.process_limit(),
                    tool.timeout_millis(),
                ),
            )
            .with_registry_path(evolution.tools_registry()),
        )
    });
    let recovered_notices = notice_repository
        .reconcile_executing(system_epoch_millis() as i64)
        .await?;
    let notice_metrics = Arc::new(NoticeMetrics::default());
    notice_metrics.record_unknown(recovered_notices);
    let task_ledger = SqliteTaskLedger::new(pool.clone());
    // Validate all rows through grouped predicates and parse each status at
    // startup. Subsequent readiness probes read at most one task.
    task_ledger.task_summary(&[]).await?;
    let approvals = SqliteApprovalRepository::new(pool.clone());
    composition.approval_control = Some(
        ApprovalControl::new(
            approvals.clone(),
            task_ledger.clone(),
            Arc::new(std::sync::Mutex::new(ScopedTokenManager::new())),
        )
        .with_ask_timeout_millis(timeouts.approval_millis),
    );
    let task_manager = TaskManager::new(std::sync::Arc::new(task_ledger.clone()));
    let watchdog_feed = TaskWatchdogFeed::new(64);
    let watchdog = Arc::new(
        TaskWatchdog::paged(
            Arc::new(task_ledger.clone()),
            Duration::from_secs(5),
            Duration::from_secs(300),
        )
        .with_approval_expiry(Arc::new(approvals))
        .with_timeout_sink(Arc::new(FeedSink(watchdog_feed.clone()))),
    );
    let health_ledger = task_ledger.clone();
    let health = Arc::new(StorageReadiness::from_probe(move || {
        let ledger = health_ledger.clone();
        async move { ledger.probe().await }
    }));
    let operation_review_repository = Arc::new(SqliteOperationReviewRepository::new(pool.clone()));
    let operation_review_host = Arc::new(OperationReviewHostService::new(
        operation_review_repository.clone(),
    ));
    let repository = operation_review_repository.clone();
    let submit: ReviewSubmit = Arc::new(move |target, request| {
        let service = OperationReviewHostService::new(Arc::new(repository.for_target(target)));
        Box::pin(async move {
            service.submit(request).await.map_err(|error| match error {
                OperationReviewHostError::Repository(error) => error,
                OperationReviewHostError::InvalidRequest(_) => {
                    StorageError::OperationReviewRejected {
                        reason: "invalid review request".into(),
                    }
                }
            })
        })
    });
    let review_routes =
        operation_review::router(review_host, operation_review_repository.clone(), submit);
    let resource_locks = SqliteResourceLockRepository::new(pool.clone());
    let outbox = SqliteOutbox::new(pool.clone());
    let publisher = std::sync::Arc::new(
        OutboxPublisher::new(std::sync::Arc::new(outbox.clone()))
            .with_timing(OUTBOX_PUBLISHER_TIMING)
            .expect("outbox publisher timing is a valid constant"),
    );
    let signal_monitor = if signal_sources.is_empty() {
        None
    } else {
        Some(Arc::new(
            SignalMonitor::new(
                signal_sources,
                Arc::new(SqliteSignalRepository::new(pool.clone())),
                signal_timing,
                Arc::new(|| system_epoch_millis() as i64),
            )
            .map_err(
                |error| crate::contracts::errors::StorageError::PreconditionFailed {
                    reason: error.to_string(),
                },
            )?
            .with_notice_gate(Arc::new(
                NoticeGate::new(
                    notice_repository.clone(),
                    *config.notification_policy(),
                    false,
                    notice_metrics.clone(),
                )
                .map_err(|error| {
                    crate::contracts::errors::StorageError::PreconditionFailed {
                        reason: error.to_string(),
                    }
                })?,
            )),
        ))
    };
    // Phase 21 Core (RFC 0268 section 4): the only assembly of the Git Core Worktree adapter and
    // the cargo gate runner, inside the same `evolution` guard. The Worktree root is
    // relative to `data_dir`; the source checkout is the workspace this binary was built from
    // (RFC 0268 section 6 has no setting for it). The scheduler re-acquires the Task's own
    // declared resources on resume, so no additional resource is pinned here.
    // Fail fast when `evolution` is configured: without a Git checkout the Core pipeline
    // could never create a Worktree. `core_source_override` is a seam for the composition
    // tests; production passes `None` and gets the build-time workspace.
    let evolution_core = config
        .evolution()
        .zip(core_inputs.as_ref())
        .map(
            |(_, inputs)| -> Result<Arc<CoreStack>, crate::contracts::errors::StorageError> {
                Ok(Arc::new(CorePipeline::new(
                    evolution_repository.clone(),
                    Arc::new(GitCoreWorktree::new(
                        inputs.source.clone(),
                        inputs.worktree_root.clone(),
                    )),
                    Arc::new(CargoGateRunner::default()),
                    inputs.policy.clone(),
                    Vec::new(),
                    SqliteApprovalRepository::new(pool.clone()),
                    task_ledger.clone(),
                    resource_locks.clone(),
                    GitWorktreeAdapter::new(inputs.source.clone(), inputs.worktree_root.clone()),
                    operation_ledger.clone(),
                    Arc::new(std::sync::Mutex::new(ScopedTokenManager::new())),
                    Arc::new(|| system_epoch_millis() as i64) as Clock,
                )))
            },
        )
        .transpose()?;
    let monitor = RuntimeStatusMonitor::new(
        task_ledger.clone(),
        resource_locks,
        RuntimeQueue::new(Arc::new(EmptyRuntimeQueueState)),
        composition.engine_ids.clone(),
        vec![
            composition.routing.chat().to_string(),
            composition.routing.task().to_string(),
        ],
        composition
            .fallback
            .chat()
            .into_iter()
            .chain(composition.fallback.task())
            .map(str::to_string)
            .collect(),
    )
    .with_task_summary(|ledger, selected| Box::pin(ledger.task_summary(selected)))
    .with_clock(Arc::new(system_epoch_millis));
    composition.watchdog = Some(watchdog.clone());
    composition.watchdog_feed = Some(watchdog_feed.clone());
    composition.health = Some(health.clone());
    // A review grant does not authorize retention. The standalone service has neither grant.
    let retention_repository = Arc::new(SqliteRetentionOrchestrationRepository::new(pool.clone()));
    let trusted_host_routes = crate::runtime::retention_orchestration_http::router(
        TrustedHostAuthorizationExtractor::Unauthorized,
        RetentionOrchestrationApi::new(RetentionOrchestrationHostService::new(
            retention_repository.clone(),
            retention_repository,
        )),
    );
    let ingress = CancellationToken::new();
    let monitor = Arc::new(monitor);
    let router = ServiceRouter::new(
        Arc::new(task_manager.clone()),
        health.clone(),
        process_identity(),
    )
    .with_runtime_status(monitor.clone())
    .with_metrics_route(crate::runtime::metrics_http::metrics_router(
        monitor.clone(),
    ))
    .with_watchdog_feed(watchdog_feed, ingress.clone())
    .with_trusted_host_routes(trusted_host_routes)
    .with_trusted_host_routes(review_routes)
    .with_inbox(notice_repository.clone())
    .build();
    composition.monitoring = Some(monitor);
    let publisher_for_service = publisher.clone();
    let mut service = ServiceLifecycle::new(router, health)
        .with_ingress_shutdown(ingress)
        .with_task(move |background| Box::pin(async move { watchdog.run(background).await }))
        .with_task(move |background| {
            Box::pin(async move { publisher_for_service.run(background).await })
        });
    if !candidates.is_empty() {
        let submitter = Arc::new(SystemReviews {
            repository: operation_review_repository,
            bindings: bindings.clone(),
        });
        service = service.with_task(move |background| {
            Box::pin(reconciliation::run(
                candidates, bindings, submitter, background,
            ))
        });
    }
    if let Some(watcher) = signal_monitor.clone() {
        service = service
            .with_task(move |background| Box::pin(async move { watcher.run(background).await }));
    }
    composition.signal_monitor = signal_monitor;
    composition.notice_repository = Some(notice_repository);
    composition.notice_metrics = Some(notice_metrics);
    composition.evolution_repository = Some(evolution_repository);
    composition.evolution_skill = evolution_skill;
    composition.evolution_tool = evolution_tool;
    composition.evolution_core = evolution_core;
    composition.service = Some(service);
    composition.task_ledger = Some(task_ledger);
    composition.task_manager = Some(task_manager);
    composition.operation_ledger = Some(operation_ledger);
    composition.operation_review_host = Some(operation_review_host);
    composition.outbox = Some(outbox);
    composition.reconciliation = Some(reconciliation);

    let workdir = std::env::current_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| ".".to_string());
    let routed_engine: Arc<dyn ExecutionEnginePort> = Arc::new(RouterEngine {
        selector: Arc::clone(&composition.router),
    });
    let sessions: Arc<dyn SessionFactory> =
        Arc::new(EngineSessionFactory::new(routed_engine.clone()));
    let orchestrator = Arc::new(Orchestrator::new(sessions));
    let background_track = BackgroundTrack::new(Arc::new(Phase23BackgroundRunner {
        workdir: workdir.clone(),
    }));
    let interactive_track = Arc::new(
        InteractiveTrack::new(
            routed_engine,
            workdir,
            internal_tool_registry(),
            governed_executor.clone(),
        )
        .with_background_track(background_track.clone()),
    );
    composition.application = Some(Arc::new(Application::new(
        orchestrator,
        interactive_track,
        background_track,
    )));
    composition.tool_permission = Some(PermissionHandle(permission_handler));
    composition.tool_executor = Some(ToolExecutorHandle(governed_executor));
    if let Some(inputs) = core_inputs.as_ref() {
        composition.review = Some(ReviewCoordinatorHandle(Arc::new(ReviewCoordinator::new(
            Arc::new(GitReviewSnapshots::new(
                inputs.source.clone(),
                inputs.worktree_root.join("reviews"),
                // The implementer vendor is the vendor of the harness the root agent runs on;
                // it is recorded per snapshot so D7 compares what actually ran.
                root_vendor,
            )),
            Arc::new(SqliteReviewSnapshotRepository::new(
                pool.clone(),
                Arc::new(system_epoch_millis),
            )),
        ))));
    }
    Ok((composition, publisher))
}

struct AgentWaitTimeouts {
    parent_millis: u64,
    approval_millis: Option<u64>,
}

/// With no agent setting, the parent still has a bounded wait but approvals do not expire.
fn agent_wait_timeouts(seconds: Option<u64>) -> Result<AgentWaitTimeouts, StorageError> {
    let approval_millis = seconds
        .map(|seconds| {
            seconds
                .checked_mul(1_000)
                .filter(|millis| i64::try_from(*millis).is_ok())
                .ok_or_else(|| StorageError::InvalidConfiguration {
                    reason: "guardrails.ask_timeout exceeds the supported duration".to_string(),
                })
        })
        .transpose()?;
    Ok(AgentWaitTimeouts {
        parent_millis: approval_millis.unwrap_or(DEFAULT_ASK_TIMEOUT_MILLIS),
        approval_millis,
    })
}

/// The production `SubTaskOrchestrator` over the SQLite orchestration stores.
///
/// The agent directory comes from `agent_defaults.agent_dir`; when it is configured but
/// cannot be loaded, startup fails rather than silently offering no spawnable peer. The
/// process-stop probe is the local one (C-18); on Windows it conservatively keeps a live PID
/// alive, so a cancel of a live worker is reported unconfirmed there.
fn build_orchestration(
    config: &Config,
    pool: &crate::adapters::storage::sqlite::Pool,
    core_inputs: Option<&CoreInputs>,
    directory: Option<AgentDirectory>,
    commands: Vec<(String, LaunchCommand)>,
) -> SubTaskOrchestrator<
    SqliteSubTaskRepository,
    SqliteAgentInbox,
    SqliteParentWaitRepository,
    SqliteTaskLedger,
> {
    let (agents, root_harness): (Arc<dyn AgentResolver>, String) = match directory {
        Some(directory) => {
            let harness = directory.spec.executor.config.harness.clone();
            (Arc::new(directory), harness)
        }
        None => (Arc::new(NoAgents), String::new()),
    };
    let mut orchestrator = SubTaskOrchestrator::new(
        Arc::new(SqliteSubTaskRepository::new(pool.clone())),
        Arc::new(SqliteAgentInbox::new(pool.clone())),
        Arc::new(SqliteParentWaitRepository::new(pool.clone())),
        Arc::new(SqliteTaskLedger::new(pool.clone())),
        OrchestrationPorts {
            agents,
            stops: Arc::new(SqliteProcessStopEvidence::new(
                pool.clone(),
                LocalProcessProbe::boxed(),
            )),
            auth: Arc::new(SqliteStandingAuthorizationStore::new(pool.clone())),
            // A child gets a worktree only when octog runs inside a build-time workspace:
            // linked worktrees and a missing checkout are refused by the Core preflight, and
            // without a source checkout no child can be given one.
            worktrees: core_inputs.map(|inputs| {
                Arc::new(GitChildWorktrees::new(
                    GitWorktreeAdapter::new(inputs.source.clone(), inputs.worktree_root.clone()),
                    Arc::new(SqliteWorktreeRecordStore::new(pool.clone())),
                    Arc::new(system_epoch_millis),
                )) as Arc<dyn ChildWorktrees>
            }),
            launcher: Some(Arc::new(LocalWorkerLauncher::new(commands)) as Arc<dyn WorkerLauncher>),
            baselines: Some(Arc::new(SqliteWorktreeBaselineRepository::new(
                pool.clone(),
            ))),
        },
        Arc::new(system_epoch_millis),
    );
    // The operator standing authorization (RFC §2.3) is declared under `agent_defaults`.
    // The TTL is converted from seconds to milliseconds because the persisted deadline is
    // compared against the epoch-millisecond clock (RFC §2.4 unit rule).
    if let Some(grant) = config.validated_standing_authorization() {
        orchestrator = orchestrator.with_operator_grant(OperatorGrant {
            principal: "operator".to_string(),
            harness_id: root_harness,
            purpose: grant.purpose,
            tool_set: serde_json::to_string(&grant.settings.tools).expect("tool names serialize"),
            ttl_millis: grant.settings.ttl_secs.saturating_mul(1000),
        });
    }
    orchestrator
}

/// The launcher command of every resolvable harness (built-in presets and enabled plugins).
///
/// Resolution is the same one the engine registry uses, so a child is always started by the
/// launcher its harness resolves to, never by a separately configured command.
fn harness_launch_commands(config: &Config) -> Vec<(String, LaunchCommand)> {
    // Use the settings validated before opening storage. Re-reading the YAML here could
    // reject a different version of the file after reconciliation has already committed.
    let loaded = plugin::load(&plugin::PluginDiscovery {
        user_level_dir: config::user_plugin_dir(),
        allowlisted: config.workspace_plugin_paths().to_vec(),
        ..Default::default()
    });
    let plugins = loaded.list();
    descriptor::builtins()
        .iter()
        .chain(plugins.iter())
        .map(|descriptor| {
            (
                descriptor.id.clone(),
                LaunchCommand {
                    executable: descriptor.command.clone(),
                    arguments: descriptor.args.clone(),
                    env_allowlist: descriptor.env_allowlist.clone(),
                    vendor: descriptor.vendor.clone(),
                },
            )
        })
        .collect()
}

/// The agent resolver used when no agent directory is declared: nothing is spawnable.
struct NoAgents;

impl AgentResolver for NoAgents {
    fn resolve(&self, _agent: &str) -> Option<crate::contracts::agent_spec::AgentSpec> {
        None
    }
}

/// The internal tool registry with the seven `sys_*` tools registered.
fn internal_tool_registry() -> InternalToolRegistry {
    let mut registry = InternalToolRegistry::new();
    register_sys_tools(&mut registry);
    registry
}
/// Adapts the Engine router to [`ExecutionEnginePort`] for the assembled tracks and Orchestrator.
struct RouterEngine {
    selector: Arc<EngineSelector>,
}

#[async_trait::async_trait]
impl ExecutionEnginePort for RouterEngine {
    fn id(&self) -> &str {
        "engine-router"
    }

    async fn create_session(
        &self,
        options: SessionOptions,
    ) -> Result<Box<dyn AgentSession>, AgentError> {
        let routed = self.selector.create_session(options).await?;
        Ok(routed.session)
    }

    async fn health_check(&self) -> Result<(), AgentError> {
        Ok(())
    }
}

/// Background Track runner seam.
///
/// Phase 23-A wires the Background Track with the governed executor, but a task turn needs an
/// Attempt identity that the scheduler assigns in P23-C; until then every submission fails closed
/// instead of inventing an Attempt binding.
struct Phase23BackgroundRunner {
    workdir: String,
}

#[async_trait::async_trait]
impl TaskRunner for Phase23BackgroundRunner {
    async fn run(
        &self,
        spec: TaskSpec,
        _cancellation: CancellationToken,
    ) -> Result<String, AgentError> {
        let _ = (&self.workdir, &spec);
        Err(AgentError::EngineUnavailable {
            reason: "background Task turns require a scheduler-assigned Attempt binding and are invoked through Orchestrator::run_turn"
                .to_string(),
        })
    }
}

fn build_signal_sources(
    config: &Config,
) -> Result<Vec<WatcherSource>, crate::contracts::errors::StorageError> {
    config
        .signal_sources()
        .iter()
        .map(|settings| match settings.kind {
            crate::contracts::signals::SignalSourceKind::Directory => {
                let limits = DirectoryLimits {
                    max_files_per_poll: settings.max_files_per_poll,
                    max_file_bytes: settings.max_file_bytes,
                    max_total_bytes: settings.max_total_bytes,
                    max_dir_entries_per_poll: settings.max_dir_entries_per_poll,
                    max_depth: settings.max_depth,
                };
                DirectorySourceConfig::new(
                    settings.id.as_str(),
                    settings.root.as_deref().unwrap_or_default(),
                    limits,
                )
                .and_then(DirectorySourceConfig::build)
                .map(|source| {
                    WatcherSource::blocking(
                        settings.id.clone(),
                        source.root().to_string(),
                        Arc::new(source),
                    )
                    .with_urgency(settings.urgency())
                })
                .map_err(|error| signal_source_config_error(settings, error))
            }
            crate::contracts::signals::SignalSourceKind::Feed => {
                let feed = FeedSourceConfig::new(
                    settings.id.as_str(),
                    settings.feed_url.as_deref().unwrap_or_default(),
                    Some(settings.max_body_bytes),
                )
                .map_err(|error| signal_source_config_error(settings, error))?;
                let transport = ReqwestTransport::new(Arc::new(ValidatingResolver::default()))
                    .map_err(|error| signal_source_config_error(settings, error))?;
                WatcherSource::new(
                    settings.id.clone(),
                    crate::contracts::signals::SignalSourceKind::Feed,
                    None,
                    Some(feed.feed_url().to_string()),
                    Arc::new(FeedSource::new(feed, Arc::new(transport))),
                )
                .map_err(
                    |error| crate::contracts::errors::StorageError::InvalidConfiguration {
                        reason: error.to_string(),
                    },
                )
                .map(|watcher| watcher.with_urgency(settings.urgency()))
            }
        })
        .collect()
}

fn signal_source_config_error(
    settings: &SignalSourceSettings,
    error: crate::contracts::signals::SignalSourceError,
) -> crate::contracts::errors::StorageError {
    use crate::contracts::signals::SignalSourceError;
    let (field, class) = match error {
        SignalSourceError::InvalidConfig { field, .. } => (field, "invalid_config"),
        SignalSourceError::ForbiddenTarget { .. } => ("feed_url", "forbidden_target"),
        SignalSourceError::TooLarge { .. } => ("limits", "too_large"),
        SignalSourceError::Timeout { .. } => ("transport", "timeout"),
        SignalSourceError::Transport { .. } => ("transport", "transport"),
        SignalSourceError::Malformed { .. } => ("source", "malformed"),
        SignalSourceError::Cancelled => ("source", "cancelled"),
    };
    crate::contracts::errors::StorageError::InvalidConfiguration {
        reason: format!("invalid signal source {}: {field}: {class}", settings.id),
    }
}

/// Poll and retry cadence of the Outbox publisher (spec §16 Phase 18: bounded polling and
/// bounded failure backoff; both stay far below the service shutdown budget so cancellation is
/// observed promptly).
const OUTBOX_PUBLISHER_TIMING: crate::runtime::outbox_publisher::PublisherTiming =
    crate::runtime::outbox_publisher::PublisherTiming {
        poll_interval: Duration::from_millis(500),
        retry_backoff: Duration::from_millis(500),
        max_backoff: Duration::from_secs(30),
    };

/// Engines this phase can offer.
///
/// The model-provider engine is a separate change; when it lands it is registered here and
/// nothing else in the runtime has to change, because the router resolves engines by id.
fn build_registry(config: &Config) -> EngineCatalog {
    build_registry_with(
        config,
        Arc::new(DenyAllTools),
        Arc::new(LedgerBoundToolExecutor::closed()),
        None,
    )
}

fn build_registry_with(
    config: &Config,
    permission: Arc<dyn PermissionHandler>,
    tools: Arc<dyn ToolExecutor>,
    ledger: Option<Arc<dyn ToolOperationLedger>>,
) -> EngineCatalog {
    let mut registry = EngineCatalog::new();
    for engine in registered_engines(config, permission, tools, ledger) {
        // A duplicate or malformed id can only come from this file, so failing loudly is correct.
        registry
            .register(engine)
            .expect("engines registered by the composition root must have unique valid ids");
    }
    registry
}

/// Concrete Engines available in this phase.
///
/// Every engine shares one permission handler: policy is a runtime-wide decision, not a per-engine
/// one, so two engines cannot end up with different answers to the same tool-call question.
///
/// The model-provider engine is registered only when a provider was configured. Registering it
/// unconditionally would make the chat Track's default engine resolve to something that cannot
/// answer a single prompt; leaving it out keeps the failure honest ("not registered" instead of
/// "no credentials" for a user who never configured one).
fn registered_engines(
    config: &Config,
    permission: Arc<dyn PermissionHandler>,
    tools: Arc<dyn ToolExecutor>,
    ledger: Option<Arc<dyn ToolOperationLedger>>,
) -> Vec<Arc<dyn ExecutionEnginePort>> {
    let mut engines: Vec<Arc<dyn ExecutionEnginePort>> = preset::PRESETS
        .iter()
        .filter_map(
            |preset| match preset.engine(config.data_dir(), permission.clone()) {
                Ok(mut engine) => {
                    if let Some(ledger) = &ledger {
                        engine = engine.with_denial_ledger(ledger.clone());
                    }
                    Some(Arc::new(engine.for_service()) as Arc<dyn ExecutionEnginePort>)
                }
                Err(error) => {
                    // A preset that cannot even be described is a bug in this file, not a user error,
                    // but one broken preset must not take the other engine down with it.
                    tracing::error!(
                        engine = preset.engine_id,
                        error = %error,
                        "acp preset rejected by configuration validation"
                    );
                    None
                }
            },
        )
        .collect();

    for (name, settings) in config.llms() {
        let llm_config = llm_config_from(settings);
        let engine_id = llm_engine_id(llm_config.provider_kind());
        let engine_id = format!("{engine_id}:{name}");
        match ModelProviderEngine::new(engine_id, llm_config, Some(tools.clone())) {
            Ok(engine) => engines.push(Arc::new(engine)),
            Err(error) => {
                tracing::error!(error = %error, "model-provider engine rejected by validation");
            }
        }
    }

    engines
}

/// Turns the parsed settings into the adapter's own configuration.
///
/// The mapping lives here and only here: `bootstrap/config.rs` never sees an adapter type, and the
/// adapter never sees an environment variable.
fn llm_config_from(settings: &LlmSettings) -> LlmEngineConfig {
    let provider = if settings.provider == "openai-compatible" {
        ProviderKind::OpenAiCompatible
    } else {
        ProviderKind::OpenAi
    };
    let mut config =
        LlmEngineConfig::new(settings.model.clone(), settings.base_url.clone()).provider(provider);
    if let Some(name) = &settings.api_key_env {
        config = config.api_key_env(name.clone());
    }
    config
}

/// Engine id for a configured provider.
///
/// The id names the dialect, not the vendor: the routing table can only pick an engine it can
/// address, and "compatible" endpoints are not OpenAI whatever they imitate. The mapping lives in
/// `kernel::routing` so the routing default computed at configuration time and the id registered
/// here cannot drift apart.
fn llm_engine_id(provider: ProviderKind) -> &'static str {
    crate::kernel::routing::llm_engine_id(provider.as_str())
}

/// Wall clock in epoch milliseconds, so the status snapshot only reports unexpired leases.
fn system_epoch_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default()
}

/// Forwards Watchdog timeouts to the SSE feed; nothing but the Task identity crosses.
struct FeedSink(TaskWatchdogFeed);

impl crate::runtime::watchdog::TaskTimeoutSink for FeedSink {
    fn timed_out(&self, task_id: &str) {
        self.0.publish(TaskWatchdogEvent::timeout(task_id));
    }
}

#[derive(Debug)]
struct EmptyRuntimeQueueState;

impl crate::runtime::status_monitor::RuntimeQueueState for EmptyRuntimeQueueState {
    fn pending_submissions(&self) -> u64 {
        0
    }

    fn queued(&self) -> u64 {
        0
    }

    fn running(&self) -> u64 {
        0
    }

    fn capacity(&self) -> [u64; 3] {
        [6, 3, 1]
    }
}

#[cfg(test)]
mod monitoring_tests {
    use super::*;
    use crate::contracts::models::{TaskId, TaskStatus};
    use crate::contracts::ports::{CreateTaskRequest, TaskRepository, TaskTransition};
    use crate::runtime::watchdog::TaskTimeoutSink;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[tokio::test]
    async fn monitoring_keeps_the_aggregate_with_either_builder_order() {
        use crate::contracts::ports::RuntimeMonitoring;

        let dir = tempfile::tempdir().unwrap();
        let pool = open(&dir.path().join("octog.db")).await.unwrap();
        migration_delta_after_second_run(&pool).await.unwrap();
        let ledger = SqliteTaskLedger::new(pool.clone());
        for (id, status) in [
            ("queued", TaskStatus::Queued),
            ("failed", TaskStatus::Failed),
        ] {
            ledger
                .create(CreateTaskRequest {
                    task_id: TaskId::new(id),
                    status,
                    created_at_millis: 1,
                })
                .await
                .unwrap();
        }
        static READS: AtomicUsize = AtomicUsize::new(0);
        let with_reader =
            |monitor: RuntimeStatusMonitor<SqliteTaskLedger, SqliteResourceLockRepository>| {
                monitor.with_task_summary(|ledger, selected| {
                    READS.fetch_add(1, Ordering::Relaxed);
                    Box::pin(ledger.task_summary(selected))
                })
            };
        fn queued(status: TaskStatus) -> bool {
            status == TaskStatus::Queued
        }
        for reader_first in [true, false] {
            let monitor = RuntimeStatusMonitor::new(
                ledger.clone(),
                SqliteResourceLockRepository::new(pool.clone()),
                RuntimeQueue::new(Arc::new(EmptyRuntimeQueueState)),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            );
            let monitor = if reader_first {
                with_reader(monitor).with_error_source(queued)
            } else {
                with_reader(monitor.with_error_source(queued))
            };
            let before = READS.load(Ordering::Relaxed);
            let snapshot = monitor.snapshot().await.unwrap();
            assert_eq!(READS.load(Ordering::Relaxed), before + 1);
            assert_eq!(
                snapshot.tasks.recent_failed_task_id.as_deref(),
                Some("queued")
            );
        }
    }

    // Deterministically interleave committed state transitions after A times out and
    // before the watchdog reaches B on the same page of the persistent store.
    struct RequeueAfterFirst(SqliteTaskLedger);
    impl TaskTimeoutSink for RequeueAfterFirst {
        fn timed_out(&self, id: &str) {
            if id != "a" {
                return;
            }
            let ledger = self.0.clone();
            std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async move {
                        use TaskStatus::{Queued, Running, WaitingApproval};
                        for (from, to) in [
                            (Running, WaitingApproval),
                            (WaitingApproval, Queued),
                            (Queued, Running),
                        ] {
                            let now = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .unwrap()
                                .as_millis() as u64;
                            ledger
                                .commit_transition(TaskTransition {
                                    task_id: TaskId::new("b"),
                                    from,
                                    to,
                                    event_kind: format!("test.{}", to.as_str()),
                                    event_payload: "{}".into(),
                                    outbox_event_id: format!("b-{}", to.as_str()),
                                    outbox_topic: "task.lifecycle".into(),
                                    timestamp_millis: now,
                                })
                                .await
                                .unwrap();
                        }
                        let fresh = ledger.get(&TaskId::new("b")).await.unwrap();
                        assert_eq!(fresh.status, Running);
                        assert!(fresh.updated_at_millis > 1);
                    });
            })
            .join()
            .unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_renewed_task_must_not_time_out_from_an_old_read() {
        let dir = tempfile::tempdir().unwrap();
        let pool = open(&dir.path().join("octog.db")).await.unwrap();
        migration_delta_after_second_run(&pool).await.unwrap();
        let ledger = SqliteTaskLedger::new(pool);
        for id in ["a", "b"] {
            ledger
                .create(CreateTaskRequest {
                    task_id: TaskId::new(id),
                    status: TaskStatus::Running,
                    created_at_millis: 1,
                })
                .await
                .unwrap();
        }
        let watcher = TaskWatchdog::paged(
            Arc::new(ledger.clone()),
            Duration::from_secs(5),
            Duration::from_secs(300),
        )
        .with_timeout_sink(Arc::new(RequeueAfterFirst(ledger.clone())));
        let expired = watcher.scan().await.unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].task_id.as_str(), "a");
        let b = ledger.get(&TaskId::new("b")).await.unwrap();
        assert_eq!(b.status, TaskStatus::Running);
        let events = ledger.events(&b.task_id).await.unwrap();
        assert_eq!(events.len(), 3);
        assert!(events.iter().all(|event| event.kind != "task.timeout"));
    }
}

#[cfg(test)]
mod agent_wait_tests {
    use super::{DEFAULT_ASK_TIMEOUT_MILLIS, StorageError, agent_wait_timeouts};

    #[test]
    fn agent_wait_defaults_apply_only_to_the_parent() {
        let defaults = agent_wait_timeouts(None).unwrap();
        assert_eq!(defaults.parent_millis, DEFAULT_ASK_TIMEOUT_MILLIS);
        assert_eq!(defaults.approval_millis, None);
        for (seconds, millis) in [(0, 0), (2, 2_000), (86_400, 86_400_000)] {
            let configured = agent_wait_timeouts(Some(seconds)).unwrap();
            assert_eq!(configured.parent_millis, millis);
            assert_eq!(configured.approval_millis, Some(millis));
        }
    }

    #[test]
    fn agent_wait_rejects_unrepresentable_durations() {
        for value in [i64::MAX as u64 / 1_000 + 1, u64::MAX] {
            assert!(matches!(
                agent_wait_timeouts(Some(value)),
                Err(StorageError::InvalidConfiguration { .. })
            ));
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use tokio::sync::mpsc;

    use super::*;
    use crate::contracts::errors::{AgentError, ToolError};
    use crate::contracts::events::AgentEvent;
    use crate::contracts::models::EffortTier;
    use crate::contracts::ports::{
        AgentSession, SessionOptions, ToolCallOutcome, ToolCallRequest, ToolExecutor,
    };
    use crate::contracts::signals::{SignalRepository, SignalSourceId};

    struct ProbeTool {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl ToolExecutor for ProbeTool {
        async fn execute(&self, request: &ToolCallRequest) -> Result<ToolCallOutcome, ToolError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ToolCallOutcome {
                ok: true,
                output_json: request.arguments_json.clone(),
            })
        }
    }

    struct ProbeEngine {
        calls: Arc<AtomicUsize>,
        tool: Arc<ProbeTool>,
    }

    #[async_trait]
    impl ExecutionEnginePort for ProbeEngine {
        fn id(&self) -> &str {
            "llm:signal-probe"
        }

        async fn create_session(
            &self,
            _options: SessionOptions,
        ) -> Result<Box<dyn AgentSession>, AgentError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(ProbeSession {
                calls: self.calls.clone(),
                tool: self.tool.clone(),
            }))
        }

        async fn health_check(&self) -> Result<(), AgentError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct ProbeSession {
        calls: Arc<AtomicUsize>,
        tool: Arc<ProbeTool>,
    }

    #[async_trait]
    impl AgentSession for ProbeSession {
        fn session_id(&self) -> &str {
            "signal-probe-session"
        }

        async fn prompt(
            &self,
            input: String,
            event_tx: mpsc::Sender<AgentEvent>,
        ) -> Result<String, AgentError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.tool
                .execute(&ToolCallRequest {
                    call_id: "probe".to_string(),
                    normalized_name: "probe.call".to_string(),
                    arguments_json: "{}".to_string(),
                })
                .await
                .map_err(|error| AgentError::Protocol {
                    reason: error.to_string(),
                })?;
            let _ = event_tx.send(AgentEvent::Completed).await;
            Ok(input)
        }

        async fn set_effort(&self, _tier: EffortTier) -> Result<(), AgentError> {
            Ok(())
        }

        async fn cancel(&self) -> Result<(), AgentError> {
            Ok(())
        }

        async fn close(&self) -> Result<(), AgentError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn signal_poll_never_calls_an_engine_or_tool() {
        let data_directory = tempfile::TempDir::new().expect("tempdir");
        let root = tempfile::TempDir::new().expect("root");
        std::fs::write(root.path().join("entry.txt"), "external change").expect("write input");
        let yaml = format!(
            "signal_sources:\n  - id: docs\n    kind: directory\n    root: '{}'\n",
            root.path().display()
        );
        let config = Config::new(data_directory.path())
            .with_engines(
                EngineRouting::new("llm:signal-probe", "llm:signal-probe"),
                FallbackPolicy::default(),
            )
            .with_signal_sources_yaml(&yaml)
            .expect("configuration");
        let engine_calls = Arc::new(AtomicUsize::new(0));
        let tool = Arc::new(ProbeTool {
            calls: AtomicUsize::new(0),
        });
        let mut registry = EngineCatalog::new();
        registry
            .register(Arc::new(ProbeEngine {
                calls: engine_calls.clone(),
                tool: tool.clone(),
            }))
            .expect("probe engine");
        let (mut composition, _publisher) = build_persistent_with_registry(
            &config,
            Some(registry),
            ToolGovernance::default(),
            None,
            None,
        )
        .await
        .expect("persistent composition");
        let service = composition
            .service()
            .expect("service")
            .with_shutdown_timeout(Duration::from_secs(2))
            .expect("shutdown timeout");
        let shutdown = CancellationToken::new();
        let server =
            tokio::spawn(service.serve("127.0.0.1:0".parse().expect("bind"), shutdown.clone()));
        let pool = crate::adapters::storage::sqlite::open(&config.database_path())
            .await
            .expect("open database");
        let repository = SqliteSignalRepository::new(pool);
        let source_id = SignalSourceId::new("docs").expect("source id");
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let state = repository
                    .load_state(&source_id)
                    .await
                    .expect("load signal state");
                if state.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("signal was not persisted");
        assert_eq!(engine_calls.load(Ordering::SeqCst), 0);
        assert_eq!(tool.calls.load(Ordering::SeqCst), 0);
        let routed = composition
            .router()
            .create_session(SessionOptions::default())
            .await
            .expect("probe routing");
        assert_eq!(routed.engine_id(), "llm:signal-probe");
        let (event_tx, _event_rx) = mpsc::channel(1);
        routed
            .session
            .prompt("probe".to_string(), event_tx)
            .await
            .expect("probe prompt");
        assert_eq!(engine_calls.load(Ordering::SeqCst), 3);
        assert_eq!(tool.calls.load(Ordering::SeqCst), 1);
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("bounded service shutdown")
            .expect("server task")
            .expect("service shutdown");
    }
}

#[cfg(test)]
mod preflight_tests {
    use super::*;

    #[test]
    fn cache_discovery_rejects_an_unsafe_manifest_even_beside_a_valid_pin() {
        use std::fs;

        let root = tempfile::tempdir().unwrap();
        let preset = preset::CLAUDE_CODE;
        let (name, version) = readiness::pin(&preset).unwrap();
        let manifest =
            serde_json::json!({"name":name, "version":version, "bin":"index.js"}).to_string();
        let install = |slot: &str| {
            let modules = root.path().join("_npx").join(slot).join("node_modules");
            let package = modules.join(name);
            fs::create_dir_all(&package).unwrap();
            fs::create_dir_all(modules.join(".bin")).unwrap();
            let shim = modules.join(".bin/claude-agent-acp");
            #[cfg(windows)]
            let shim = shim.with_extension("exe");
            fs::write(&shim, b"fixture").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&shim, fs::Permissions::from_mode(0o700)).unwrap();
            }
            fs::write(package.join("package.json"), &manifest).unwrap();
            fs::write(package.join("index.js"), b"fixture").unwrap();
            modules
        };
        let valid = [install("first")];
        let discover = || cached_bridge(root.path(), &preset);
        assert_eq!(discover().unwrap(), valid);
        let other = install("second");
        let path = other.join(name).join("package.json");
        fs::write(&path, "invalid").unwrap();
        assert_eq!(discover().unwrap(), valid);
        // Valid JSON padded beyond the bound must not be parsed as a second pin.
        fs::write(&path, format!("{manifest}{}", " ".repeat(1024 * 1024))).unwrap();
        assert_eq!(discover(), Err(ReadinessReason::AttestationFailed));
        let node = root.path().join("node");
        fs::write(&node, b"fixture").unwrap();
        assert!(matches!(
            BridgeArtifact::resolve(&preset, &other, &node),
            Err(ReadinessReason::AttestationFailed)
        ));
        #[cfg(unix)]
        {
            fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(valid[0].join(name).join("package.json"), &path).unwrap();
            assert_eq!(discover(), Err(ReadinessReason::AttestationFailed));
        }
    }

    #[test]
    fn run_compilation_binds_role_to_position_and_proof_to_the_pin() {
        let directory =
            AgentDirectory::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/polly"))
                .unwrap();
        let brain = RunSession::compile(&directory.spec, SessionRole::Brain).unwrap();
        let peer =
            RunSession::compile(&directory.peers["claude_code"], SessionRole::Worker).unwrap();
        let worker = RunSession::compile(&directory.peers["codex"], SessionRole::Worker).unwrap();
        assert_eq!(brain.preset.engine_id, peer.preset.engine_id);
        assert_eq!(brain.options.role, SessionRole::Brain);
        assert_eq!(peer.options.role, SessionRole::Worker);
        assert_eq!(
            worker.options.permission_mode,
            crate::contracts::ports::PermissionMode::ReadOnly
        );
        assert_eq!(readiness::pin(&brain.preset).unwrap().1, "0.117.1");
        assert_eq!(readiness::pin(&worker.preset).unwrap().1, "2.14.1");
        assert!(brain.attested_artifact(&[]).is_err());
        assert!(peer.attested_artifact(&[PathBuf::new()]).is_err());
        assert!(
            brain
                .attested_artifact(&[PathBuf::new(), PathBuf::new()])
                .is_err()
        );
        assert_eq!(
            brain.tool_surface(),
            Err(ReadinessReason::AttestationFailed)
        );
    }

    #[test]
    fn run_rejects_unusable_versions_and_only_compares_numeric_releases() {
        assert!(release("2.9.0").unwrap() < release("2.14.1").unwrap());
        for version in [
            "",
            "latest",
            "2.01.3",
            "+1.0.0",
            "1.0",
            "1.0.0.0",
            "0.117.1-rc",
        ] {
            assert!(release(version).is_none());
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "requires the two pinned packages and explicitly allowlisted test credentials"]
    async fn authenticated_worker_readiness_uses_the_dispatch_snapshot() {
        let directory =
            AgentDirectory::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/polly"))
                .unwrap();
        let (snapshot, unavailable) = probe_workers(&directory, probe_session).await;
        assert!(unavailable.is_empty());
        let info = snapshot.session_info(&directory);
        assert!(info.declared_package_harnesses.is_empty());
        assert_eq!(info.configured_harnesses.len(), 2);
        for (key, status) in info.configured_harnesses {
            assert_eq!(
                status == ReadinessStatus::Ready,
                matches!(key.as_str(), "claude-native" | "codex-native"),
                "{key}: {}",
                status.as_str()
            );
        }
        assert_eq!(info.spawnable_agents, ["claude_code", "codex"]);
    }

    #[tokio::test]
    async fn run_snapshot_survives_a_worker_transport_failure_and_blocks_queueing() {
        use crate::contracts::errors::StorageError;
        use crate::contracts::models::{AttemptId, TaskId};
        use crate::runtime::orchestration::{
            SendRefusal, SessionSendRequest, ToolExecutionIdentity,
        };
        let directory =
            AgentDirectory::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/polly"))
                .unwrap();
        for failed in [preset::CLAUDE_CODE, preset::CODEX] {
            let (snapshot, errors) = probe_workers(&directory, async |worker| {
                assert_eq!(worker.options.role, SessionRole::Worker);
                if worker.preset.engine_id == failed.engine_id {
                    Err(ProbeFailure::Transport)
                } else {
                    Ok(true)
                }
            })
            .await;
            assert_eq!(errors, [failed.engine_id]);
            assert_eq!(snapshot.session_info(&directory).spawnable_agents.len(), 1);
        }
        let (none, _) = probe_workers(&directory, async |_| Ok(false)).await;
        assert!(none.session_info(&directory).spawnable_agents.is_empty());
        let (snapshot, _) = probe_workers(&directory, async |worker| {
            if worker.preset.engine_id == preset::CODEX.engine_id {
                Err(ProbeFailure::Rejected(ReadinessReason::ModeUnsupported))
            } else {
                Ok(true)
            }
        })
        .await;
        let expected = snapshot.session_info(&directory);
        assert_eq!(expected.spawnable_agents, ["claude_code"]);
        let temp = tempfile::tempdir().unwrap();
        let config = Config::new(temp.path());
        let pool = open(&config.database_path()).await.unwrap();
        let service = build_orchestration(&config, &pool, None, Some(directory), Vec::new())
            .with_harnesses(snapshot);
        assert_eq!(service.session_get_info(), expected);
        assert!(expected.declared_package_harnesses.is_empty());
        assert_eq!(
            expected
                .configured_harnesses
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["claude-native", "codex-native"]
        );
        let result = service
            .session_send(
                &ToolExecutionIdentity {
                    task_id: TaskId::new("parent"),
                    root_task_id: TaskId::new("parent"),
                    attempt_id: AttemptId::new("attempt"),
                    snapshot_hash: String::new(),
                },
                SessionSendRequest {
                    agent: "codex".into(),
                    title: "blocked".into(),
                    message: "blocked".into(),
                },
            )
            .await;
        assert!(
            matches!(result, Err(SendRefusal::Storage(StorageError::PreconditionFailed {reason}))
            if reason == "harness unavailable: mode-unsupported")
        );
        pool.close().await;
    }

    /// Isolated fixture Git invocation: no inherited configuration or prompts.
    fn fixture_git(root: &Path, args: &[&str]) {
        let config = tempfile::NamedTempFile::new().expect("empty git config");
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", config.path())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", "octog")
            .env("GIT_AUTHOR_EMAIL", "octog@example.com")
            .env("GIT_COMMITTER_NAME", "octog")
            .env("GIT_COMMITTER_EMAIL", "octog@example.com")
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?} failed");
    }

    #[test]
    fn preflight_resolves_a_relative_data_directory_to_an_absolute_worktree_root() {
        // `git -C <source> worktree add <relative>` reads the path against the source
        // checkout; the adapters must receive the Runtime's absolute data directory.
        let base = tempfile::tempdir().expect("base tempdir");
        let root = base.path().join("workspace");
        std::fs::create_dir(&root).expect("mkdir");
        fixture_git(&root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("README.md"), b"base\n").expect("write");
        fixture_git(&root, &["add", "--all"]);
        fixture_git(&root, &["commit", "-qm", "base", "--no-verify"]);
        // A relative data directory outside every Git work tree: the loader only checks
        // the resolved form, so the composition must hand the adapters that same form.
        let depth = std::env::current_dir().expect("cwd").ancestors().count() - 1;
        let mut data = PathBuf::new();
        for _ in 0..depth {
            data.push("..");
        }
        data.push("octog-preflight-relative-probe");
        assert!(
            data.is_relative(),
            "fixture data directory must be relative"
        );
        let yaml = format!(
            "evolution:\n  skills_dir: skills\n  audit_repo_dir: evolution-audit\n  tools_registry: tools/registry.json\n  worktree_root: worktrees\n  tool:\n    cpu_count: 1\n    memory_bytes: 268435456\n    process_limit: 64\n    timeout_millis: 30000\n  core:\n    stable_commit: \"{}\"\n    allowed_paths:\n      - src/runtime/\n    gate_timeout_millis: 1800000\n    worktree_retention_millis: 604800000\n",
            "e".repeat(40)
        );
        let config = Config::new(&data)
            .with_signal_sources_yaml(&yaml)
            .expect("config");
        let inputs = preflight_core(&config, Some(&root))
            .expect("preflight")
            .expect("core inputs");
        let cwd = std::env::current_dir().expect("cwd");
        assert_eq!(
            inputs.worktree_root,
            cwd.join(&data).join("worktrees"),
            "the worktree root is the data directory resolved against the Runtime"
        );
        assert!(
            !inputs.worktree_root.starts_with(&root),
            "the worktree root must never fall inside the source checkout"
        );
    }

    #[test]
    fn preflight_rejects_a_non_checkout_path_as_a_configuration_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = evolution_config(dir.path());
        // An existing directory without `.git`: a configured source that is not a checkout.
        let empty = dir.path().join("not-a-checkout");
        std::fs::create_dir(&empty).expect("mkdir");
        let error = preflight_core_with(&config, Some(&empty), unreachable_git)
            .err()
            .expect("not a checkout");
        assert!(
            matches!(
                error,
                crate::contracts::errors::StorageError::InvalidConfiguration { .. }
            ),
            "{error:?}"
        );
        // `.git` as a file (a linked worktree) is a configuration error too; the git seam
        // proves it is classified before Git is ever consulted.
        std::fs::write(empty.join(".git"), b"gitdir: elsewhere").expect("write .git");
        let error = preflight_core_with(&config, Some(&empty), unreachable_git)
            .err()
            .expect("linked worktree");
        assert!(
            matches!(
                error,
                crate::contracts::errors::StorageError::InvalidConfiguration { .. }
            ),
            "{error:?}"
        );
    }

    #[test]
    fn preflight_reports_git_that_cannot_run_as_an_environment_failure() {
        let base = tempfile::tempdir().expect("base tempdir");
        let root = base.path().join("workspace");
        std::fs::create_dir(&root).expect("mkdir");
        fixture_git(&root, &["init", "-q", "-b", "main"]);
        let config = evolution_config(base.path());
        let failing = |_: &Path, _: &[&str]| -> Result<String, GitCommandError> {
            Err(GitCommandError::NotRunnable(std::io::Error::other(
                "git is not installed",
            )))
        };
        let error = preflight_core_with(&config, Some(&root), failing)
            .err()
            .expect("git missing");
        assert!(
            matches!(
                error,
                crate::contracts::errors::StorageError::PreconditionFailed { .. }
            ),
            "{error:?}"
        );
        // Git ran and rejected the directory (an empty `.git` directory passes the shape
        // check): a configuration error, so a non-checkout still exits with 2.
        let exited = |_: &Path, _: &[&str]| -> Result<String, GitCommandError> {
            Err(GitCommandError::Exited {
                stderr_summary: "fatal: not a git repository".to_string(),
            })
        };
        let empty = base.path().join("empty-git");
        std::fs::create_dir_all(empty.join(".git")).expect("mkdir .git");
        let error = preflight_core_with(&config, Some(&empty), exited)
            .err()
            .expect("git rejected the directory");
        assert!(
            matches!(
                error,
                crate::contracts::errors::StorageError::InvalidConfiguration { .. }
            ),
            "{error:?}"
        );
    }

    use crate::adapters::worktree::git::GitCommandError;
    fn unreachable_git(_: &Path, _: &[&str]) -> Result<String, GitCommandError> {
        panic!("git must not be consulted before the checkout shape is accepted")
    }

    fn evolution_config(data_dir: &Path) -> Config {
        let yaml = "evolution:\n  skills_dir: skills\n  audit_repo_dir: evolution-audit\n  tools_registry: tools/registry.json\n  worktree_root: worktrees\n  tool:\n    cpu_count: 1\n    memory_bytes: 268435456\n    process_limit: 64\n    timeout_millis: 30000\n  core:\n    stable_commit: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n    allowed_paths:\n      - src/runtime/\n    gate_timeout_millis: 1800000\n    worktree_retention_millis: 604800000\n";
        Config::new(data_dir)
            .with_signal_sources_yaml(yaml)
            .expect("config")
    }
}

// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Runtime configuration (spec §3.3).
//!
//! The **program directory** and the **runtime data directory** must be kept strictly apart:
//! the program can be rolled back or cleaned up, but long-lived user data must not disappear
//! with it. Phase 0 resolves the data directory only, and only from an environment variable or
//! the default value — config-file parsing waits until a phase that introduces TOML support
//! through `serde`, so no dependency is added ahead of time.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use thiserror::Error;

use crate::contracts::evolution::is_sha256_hex;
use crate::contracts::models::EngineKind;
use crate::contracts::notices::Urgency;
use crate::contracts::signals::{SignalSourceId, SignalSourceKind};
use crate::kernel::routing::{EngineRouting, FallbackPolicy};
use crate::runtime::notification_policy::NotificationPolicyConfig;

/// Environment variable that explicitly sets the data directory.
pub const ENV_DATA_DIR: &str = "OCTOG_DATA_DIR";

/// Environment variable selecting the Interactive Track Engine (spec §2.2).
pub const ENV_ENGINE_CHAT: &str = "OCTOG_ENGINE_CHAT";

/// Environment variable selecting the Background Track Engine (spec §2.2).
pub const ENV_ENGINE_TASK: &str = "OCTOG_ENGINE_TASK";

/// Environment variable selecting the Interactive Track fallback Engine; empty disables it.
pub const ENV_ENGINE_FALLBACK_CHAT: &str = "OCTOG_ENGINE_FALLBACK_CHAT";

/// Environment variable selecting the Background Track fallback Engine; empty disables it.
pub const ENV_ENGINE_FALLBACK_TASK: &str = "OCTOG_ENGINE_FALLBACK_TASK";

/// Environment variable holding the model-provider endpoint; unset means "no LLM Engine".
pub const ENV_LLM_BASE_URL: &str = "OCTOG_LLM_BASE_URL";

/// Environment variable holding the model name for the provider endpoint.
pub const ENV_LLM_MODEL: &str = "OCTOG_LLM_MODEL";

/// Environment variable holding the **name** of the variable that carries the API key.
pub const ENV_LLM_API_KEY_ENV: &str = "OCTOG_LLM_API_KEY_ENV";

/// Prefix for named provider-dialect variables: `OCTOG_LLM_<NAME>_PROVIDER`.
pub const ENV_LLM_PROVIDER: &str = "OCTOG_LLM_PROVIDER";

/// Environment variable selecting the Background Track model provider.
pub const ENV_LLM_TASK_BASE_URL: &str = "OCTOG_LLM_TASK_BASE_URL";

/// Environment variable holding the Background Track model name.
pub const ENV_LLM_TASK_MODEL: &str = "OCTOG_LLM_TASK_MODEL";

/// Environment variable naming the variable that carries the Background Track API key.
pub const ENV_LLM_TASK_API_KEY_ENV: &str = "OCTOG_LLM_TASK_API_KEY_ENV";

/// Environment variable selecting the Background Track provider dialect.
pub const ENV_LLM_TASK_PROVIDER: &str = "OCTOG_LLM_TASK_PROVIDER";
/// Environment variable holding the HTTP bind address.
pub const ENV_SERVICE_BIND: &str = "OCTOG_SERVICE_BIND";
/// Environment variable holding the graceful shutdown timeout in milliseconds.
pub const ENV_SERVICE_SHUTDOWN_TIMEOUT_MS: &str = "OCTOG_SERVICE_SHUTDOWN_TIMEOUT_MS";
/// Environment variable naming the UTF-8 TOML file containing signal, quiet-gate and
/// evolution settings.
pub const ENV_SIGNAL_SOURCES_FILE: &str = "OCTOG_SIGNAL_SOURCES_FILE";

/// Runtime configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    data_dir: PathBuf,
    routing: EngineRouting,
    fallback: FallbackPolicy,
    llms: BTreeMap<String, LlmSettings>,
    service: ServiceConfig,
    signal_sources: Vec<SignalSourceSettings>,
    signal_poll_interval: Duration,
    notification_policy: NotificationPolicyConfig,
    evolution: Option<EvolutionSettings>,
    workspace_plugin_paths: Vec<PathBuf>,
    agent_dir: Option<PathBuf>,
    standing_authorization: Option<StandingAuthorizationSettings>,
}

/// Plain settings of one `[[signal_sources]]` entry; concrete adapters are built only by the
/// composition root.
#[derive(Clone, PartialEq, Eq)]
pub struct SignalSourceSettings {
    pub(crate) id: SignalSourceId,
    pub(crate) kind: SignalSourceKind,
    pub(crate) root: Option<String>,
    pub(crate) feed_url: Option<String>,
    pub(crate) max_files_per_poll: usize,
    pub(crate) max_file_bytes: u64,
    pub(crate) max_total_bytes: u64,
    pub(crate) max_dir_entries_per_poll: usize,
    pub(crate) max_depth: usize,
    pub(crate) max_body_bytes: usize,
    pub(crate) urgency: Urgency,
}

impl std::fmt::Debug for SignalSourceSettings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SignalSourceSettings")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl SignalSourceSettings {
    /// Creates directory settings with the RFC 0229 defaults; startup performs path validation.
    pub fn directory(id: &str, root: &str) -> Result<Self, ConfigError> {
        let id = validated_id(id)?;
        Ok(Self {
            id,
            kind: SignalSourceKind::Directory,
            root: Some(root.to_string()),
            feed_url: None,
            max_files_per_poll: 10_000,
            max_file_bytes: 1_048_576,
            max_total_bytes: 67_108_864,
            max_dir_entries_per_poll: 100_000,
            max_depth: 16,
            max_body_bytes: 1_048_576,
            urgency: Urgency::Normal,
        })
    }

    /// Creates feed settings with the RFC 0229 defaults; startup performs URL validation.
    pub fn feed(id: &str, feed_url: &str) -> Result<Self, ConfigError> {
        let id = validated_id(id)?;
        Ok(Self {
            id,
            kind: SignalSourceKind::Feed,
            root: None,
            feed_url: Some(feed_url.to_string()),
            max_files_per_poll: 10_000,
            max_file_bytes: 1_048_576,
            max_total_bytes: 67_108_864,
            max_dir_entries_per_poll: 100_000,
            max_depth: 16,
            max_body_bytes: 1_048_576,
            urgency: Urgency::Normal,
        })
    }

    /// Validated stable identifier.
    pub fn id(&self) -> &SignalSourceId {
        &self.id
    }

    /// Configured notice urgency.
    pub fn urgency(&self) -> Urgency {
        self.urgency
    }
}

/// Phase 7 service lifecycle configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceConfig {
    bind: SocketAddr,
    shutdown_timeout: Duration,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 8080)),
            shutdown_timeout: Duration::from_secs(10),
        }
    }
}

impl ServiceConfig {
    /// Creates a validated service configuration.
    pub fn new(bind: SocketAddr, shutdown_timeout: Duration) -> Result<Self, ConfigError> {
        if shutdown_timeout.is_zero() {
            return Err(ConfigError::InvalidServiceConfig {
                reason: "shutdown timeout must be greater than zero".to_string(),
            });
        }
        Ok(Self {
            bind,
            shutdown_timeout,
        })
    }

    /// Address the HTTP service binds.
    pub const fn bind(&self) -> SocketAddr {
        self.bind
    }

    /// Maximum time spent on graceful resource release.
    pub const fn shutdown_timeout(&self) -> Duration {
        self.shutdown_timeout
    }
}

/// Model-provider settings, as plain values.
///
/// Deliberately **not** the adapter's own configuration type: `bootstrap/config.rs` may not name
/// an adapter (spec §3.2 item 6), so it parses and validates the environment here and leaves
/// turning these values into an engine to `composition_root.rs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmSettings {
    /// Endpoint root, for example `https://api.openai.com/v1`.
    pub base_url: String,
    /// Model name.
    pub model: String,
    /// Name of the variable holding the API key, never the key itself.
    pub api_key_env: Option<String>,
    /// Provider dialect: `openai` or `openai-compatible`.
    pub provider: String,
}

impl Config {
    /// Builds a configuration from the given data directory, with default engine routing.
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            routing: EngineRouting::default(),
            fallback: FallbackPolicy::default(),
            llms: BTreeMap::new(),
            service: ServiceConfig::default(),
            signal_sources: Vec::new(),
            signal_poll_interval: Duration::from_secs(300),
            notification_policy: NotificationPolicyConfig::default(),
            evolution: None,
            workspace_plugin_paths: Vec::new(),
            agent_dir: None,
            standing_authorization: None,
        }
    }

    /// Replaces the signal source list after validating identifiers and uniqueness.
    pub fn with_signal_sources(
        mut self,
        sources: Vec<SignalSourceSettings>,
    ) -> Result<Self, ConfigError> {
        validate_unique_sources(&sources)?;
        self.signal_sources = sources;
        Ok(self)
    }

    /// Replaces the quiet-gate configuration after fail-closed validation.
    pub fn with_notification_policy(
        mut self,
        notification_policy: NotificationPolicyConfig,
    ) -> Result<Self, ConfigError> {
        notification_policy
            .validate()
            .map_err(notice_config_error)?;
        self.notification_policy = notification_policy;
        Ok(self)
    }

    /// Parses the strict signal-source, quiet-gate and evolution configuration surfaces.
    ///
    /// The evolution parser runs first so that an unknown `[evolution…]` table is reported as an
    /// evolution error by the parser that owns those tables, not by the signal-source parsers.
    pub fn with_signal_sources_toml(mut self, input: &str) -> Result<Self, ConfigError> {
        self.evolution = evolution_from_toml(input)?;
        self.workspace_plugin_paths = agent_defaults_from_toml(input)?;
        self.agent_dir = agent_dir_from_toml(input)?;
        self.standing_authorization = standing_authorization_from_toml(input)?;
        self.signal_sources = signal_sources_from_toml(input)?;
        self.notification_policy = notification_policy_from_toml(input)?;
        self.resolve_evolution_paths()?;
        Ok(self)
    }

    /// Sets the global watcher interval; `SignalMonitor` enforces its ten-second minimum.
    pub fn with_signal_poll_interval(mut self, poll_interval: Duration) -> Self {
        self.signal_poll_interval = poll_interval;
        self
    }

    /// Configures the Interactive Track model-provider engine.
    ///
    /// A provider endpoint is opt-in: without it the runtime has no LLM Engine registered, which
    /// is honest for a build that was never given a model to call.
    pub fn with_llm(self, llm: LlmSettings) -> Self {
        self.with_named_llm("chat", llm)
    }

    /// Configures a named model-provider engine.
    pub fn with_named_llm(mut self, name: impl Into<String>, llm: LlmSettings) -> Self {
        let name = provider_name_or_default(&name.into()).to_string();
        if name == "chat" {
            self.apply_llm_chat_default();
        }
        self.llms.insert(name, llm);
        self.apply_llm_task_default();
        self.apply_llm_chat_default();
        self
    }

    /// Points an Interactive Track that was left at its default at the engine the provider registers.
    ///
    /// A provider is registered under its dialect id (`llm:openai-compatible` for a compatible
    /// endpoint), so the built-in default `llm:openai` would name an engine that does not exist and
    /// every Chat turn would fail with "not found". Only a Track still holding the default is
    /// touched: an id the operator configured is never rewritten, because a wrong explicit id has
    /// to fail visibly instead of being quietly corrected.
    fn apply_llm_chat_default(&mut self) {
        if self.routing.chat() != EngineRouting::default().chat() {
            return;
        }
        let Some((name, settings)) = self.llms.get_key_value("chat") else {
            return;
        };
        self.routing =
            EngineRouting::new(settings.engine_id(name), self.routing.task().to_string());
    }

    /// Applies the Background Track default to the built-in ACP agent id.
    fn apply_llm_task_default(&mut self) {
        if self.routing.task() != EngineRouting::default().task() {
            return;
        }
        let Some((name, settings)) = self.llms.get_key_value("task") else {
            return;
        };
        self.routing =
            EngineRouting::new(self.routing.chat().to_string(), settings.engine_id(name));
    }

    /// Replaces the engine routing and fallback policy.
    pub fn with_engines(mut self, routing: EngineRouting, fallback: FallbackPolicy) -> Self {
        self.routing = routing;
        self.fallback = fallback;
        self
    }

    /// Loads the configuration from the environment.
    ///
    /// Uses `OCTOG_DATA_DIR` when it is non-empty, otherwise falls back to
    /// [`default_data_dir`]. Engine routing comes from `OCTOG_ENGINE_CHAT` /
    /// `OCTOG_ENGINE_TASK`, and the optional fallbacks from `OCTOG_ENGINE_FALLBACK_CHAT` /
    /// `OCTOG_ENGINE_FALLBACK_TASK`.
    pub fn from_env() -> Result<Self, ConfigError> {
        let data_dir = match std::env::var(ENV_DATA_DIR) {
            Ok(value) if !value.trim().is_empty() => PathBuf::from(value),
            _ => default_data_dir()?,
        };
        let evolution =
            signal_sources_file_evolution(std::env::var_os(ENV_SIGNAL_SOURCES_FILE).as_deref())?;
        let workspace_plugin_paths =
            agent_defaults_from_file(std::env::var_os(ENV_SIGNAL_SOURCES_FILE).as_deref())?;
        let agent_dir = agent_dir_from_file(std::env::var_os(ENV_SIGNAL_SOURCES_FILE).as_deref())?;
        let standing_authorization =
            standing_authorization_from_file(std::env::var_os(ENV_SIGNAL_SOURCES_FILE).as_deref())?;
        let (signal_sources, notification_policy) =
            signal_config_from_file(std::env::var_os(ENV_SIGNAL_SOURCES_FILE).as_deref())?;
        let chat = std::env::var(ENV_ENGINE_CHAT).ok();
        let task = std::env::var(ENV_ENGINE_TASK).ok();
        let fallback_chat = std::env::var(ENV_ENGINE_FALLBACK_CHAT).ok();
        let fallback_task = std::env::var(ENV_ENGINE_FALLBACK_TASK).ok();
        let (routing, fallback) = engine_config_from_values(
            chat.as_deref(),
            task.as_deref(),
            fallback_chat.as_deref(),
            fallback_task.as_deref(),
        )?;
        let service = service_config_from_values(
            std::env::var(ENV_SERVICE_BIND).ok().as_deref(),
            std::env::var(ENV_SERVICE_SHUTDOWN_TIMEOUT_MS)
                .ok()
                .as_deref(),
        )?;
        let mut llms = BTreeMap::new();
        for (name, (base_url, model, api_key_env, provider)) in [
            (
                "chat",
                (
                    std::env::var(ENV_LLM_BASE_URL).ok(),
                    std::env::var(ENV_LLM_MODEL).ok(),
                    std::env::var(ENV_LLM_API_KEY_ENV).ok(),
                    std::env::var(ENV_LLM_PROVIDER).ok(),
                ),
            ),
            (
                "task",
                (
                    std::env::var(ENV_LLM_TASK_BASE_URL).ok(),
                    std::env::var(ENV_LLM_TASK_MODEL).ok(),
                    std::env::var(ENV_LLM_TASK_API_KEY_ENV).ok(),
                    std::env::var(ENV_LLM_TASK_PROVIDER).ok(),
                ),
            ),
        ] {
            let llm = llm_engine_from_values(
                base_url.as_deref(),
                model.as_deref(),
                api_key_env.as_deref(),
                provider.as_deref(),
            )?;
            if let Some(llm) = llm {
                llms.insert(name.to_string(), llm);
            }
        }

        // A configured provider is registered under its own dialect id, so the Interactive Track default
        // has to follow it (see `apply_llm_chat_default`). An explicitly configured id is only
        // respected, never rewritten.
        let chat = if chat.is_none() {
            llms.get("chat").map(|settings| settings.engine_id("chat"))
        } else {
            None
        };
        let task = if task.is_none() && llms.contains_key("task") {
            Some(llms["task"].engine_id("task"))
        } else {
            None
        };
        let routing = apply_llm_defaults(routing, chat, task);
        let mut config = Self {
            data_dir,
            routing,
            fallback,
            llms,
            service,
            signal_sources,
            signal_poll_interval: Duration::from_secs(300),
            notification_policy,
            evolution,
            workspace_plugin_paths,
            agent_dir,
            standing_authorization,
        };
        config.resolve_evolution_paths()?;
        Ok(config)
    }

    /// Data directory (Memory, Artifacts, Worktree and the database all live below it).
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Workspace harness plugin paths enabled by `[agent_defaults] workspace_plugin_paths`
    /// (RFC 0006 §2.6 item 3, source priority 2). Paths are kept exactly as written.
    pub fn workspace_plugin_paths(&self) -> &[PathBuf] {
        &self.workspace_plugin_paths
    }

    /// Agent directory declared by `[agent_defaults] agent_dir` (RFC 0006 §1.1), the source
    /// of the peers `sys_session_send` / `sys_session_create` may start. `None` when no
    /// directory is declared: the tools stay registered but refuse every spawn.
    pub fn agent_dir(&self) -> Option<&Path> {
        self.agent_dir.as_deref()
    }

    /// Operator standing authorization declared under `[agent_defaults]` (RFC 0006 §2.3).
    /// `None` when it is not declared: no `sys_session_*` dispatch is allowed.
    pub fn standing_authorization(&self) -> Option<&StandingAuthorizationSettings> {
        self.standing_authorization.as_ref()
    }

    /// SQLite database path: `${data_dir}/octog.db`.
    pub fn database_path(&self) -> PathBuf {
        self.data_dir.join("octog.db")
    }

    /// Engine id selected per Track.
    pub fn routing(&self) -> &EngineRouting {
        &self.routing
    }

    /// Substitute Engine per Track, when one is configured.
    pub fn fallback(&self) -> &FallbackPolicy {
        &self.fallback
    }

    /// Named model-provider configurations, keyed by configuration name.
    pub fn llms(&self) -> &BTreeMap<String, LlmSettings> {
        &self.llms
    }

    /// Phase 7 service lifecycle settings.
    pub fn service(&self) -> &ServiceConfig {
        &self.service
    }

    /// Configured external signal sources.
    pub fn signal_sources(&self) -> &[SignalSourceSettings] {
        &self.signal_sources
    }

    /// Global interval shared by all signal source tasks.
    pub fn signal_poll_interval(&self) -> Duration {
        self.signal_poll_interval
    }

    /// Validated Phase 20 quiet-gate configuration.
    pub fn notification_policy(&self) -> &NotificationPolicyConfig {
        &self.notification_policy
    }

    /// Validated Phase 21 evolution configuration, absent when `[evolution]` is not configured.
    pub fn evolution(&self) -> Option<&EvolutionSettings> {
        self.evolution.as_ref()
    }

    /// Resolves the evolution paths against `data_dir` and applies the RFC 0268 section 6
    /// location rules. Fail-closed: a violation leaves the configuration unusable.
    fn resolve_evolution_paths(&mut self) -> Result<(), ConfigError> {
        let Some(evolution) = self.evolution.as_mut() else {
            return Ok(());
        };
        let data_dir = normalize_lexical(&absolute(&self.data_dir)?);
        for (field, target) in [
            ("skills_dir", &mut evolution.skills_dir),
            ("audit_repo_dir", &mut evolution.audit_repo_dir),
            ("tools_registry", &mut evolution.tools_registry),
            ("worktree_root", &mut evolution.worktree_root),
        ] {
            if target.is_absolute() {
                return Err(evolution_error(
                    field,
                    "must be relative to the data directory",
                ));
            }
            let resolved = normalize_lexical(&data_dir.join(&*target));
            if resolved == data_dir || !resolved.starts_with(&data_dir) {
                return Err(evolution_error(
                    field,
                    "must resolve inside the data directory",
                ));
            }
            if field == "worktree_root" && inside_git_work_tree(&resolved) {
                return Err(evolution_error(
                    field,
                    "must be outside every Git work tree",
                ));
            }
            *target = resolved
                .strip_prefix(&data_dir)
                .unwrap_or(&resolved)
                .to_path_buf();
        }
        Ok(())
    }
}

/// Phase 21 `[evolution.tool]` Sandbox limits (RFC 0268 section 6).
#[derive(Debug, Clone, PartialEq)]
pub struct EvolutionToolSettings {
    cpu_count: f64,
    memory_bytes: u64,
    process_limit: u32,
    timeout_millis: u64,
}

impl Eq for EvolutionToolSettings {}

impl EvolutionToolSettings {
    /// Sandbox CPU fraction passed to `SandboxConfig`.
    pub fn cpu_count(&self) -> f64 {
        self.cpu_count
    }

    /// Sandbox memory limit in bytes.
    pub const fn memory_bytes(&self) -> u64 {
        self.memory_bytes
    }

    /// Sandbox process limit.
    pub const fn process_limit(&self) -> u32 {
        self.process_limit
    }

    /// Validation wall-clock budget; a timeout fails the request.
    pub const fn timeout_millis(&self) -> u64 {
        self.timeout_millis
    }
}

/// Phase 21 `[evolution.core]` Worktree policy (RFC 0268 section 6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvolutionCoreSettings {
    stable_commit: String,
    allowed_paths: Vec<String>,
    gate_timeout_millis: u64,
    worktree_retention_millis: u64,
}

impl EvolutionCoreSettings {
    /// 40-hex commit every Core gate and approval is bound to.
    pub fn stable_commit(&self) -> &str {
        &self.stable_commit
    }

    /// Path prefixes a Core patch may touch; never a Supervisor path.
    pub fn allowed_paths(&self) -> &[String] {
        &self.allowed_paths
    }

    /// Timeout of each Core gate in milliseconds.
    pub const fn gate_timeout_millis(&self) -> u64 {
        self.gate_timeout_millis
    }

    /// How long a final-state Worktree is kept, in milliseconds.
    pub const fn worktree_retention_millis(&self) -> u64 {
        self.worktree_retention_millis
    }
}

/// Phase 21 `[evolution]` settings with data-directory-relative paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvolutionSettings {
    skills_dir: PathBuf,
    audit_repo_dir: PathBuf,
    tools_registry: PathBuf,
    worktree_root: PathBuf,
    tool: EvolutionToolSettings,
    core: EvolutionCoreSettings,
}

impl EvolutionSettings {
    /// Root of Skill Tier writes, relative to the data directory.
    pub fn skills_dir(&self) -> &Path {
        &self.skills_dir
    }

    /// Dedicated Git audit repository, relative to the data directory.
    pub fn audit_repo_dir(&self) -> &Path {
        &self.audit_repo_dir
    }

    /// Tool registry file, relative to the data directory.
    pub fn tools_registry(&self) -> &Path {
        &self.tools_registry
    }

    /// Root of Core Worktrees, relative to the data directory.
    pub fn worktree_root(&self) -> &Path {
        &self.worktree_root
    }

    /// Tool Sandbox limits.
    pub fn tool(&self) -> &EvolutionToolSettings {
        &self.tool
    }

    /// Core Worktree policy.
    pub fn core(&self) -> &EvolutionCoreSettings {
        &self.core
    }
}

/// A configured path is forbidden when it covers a Supervisor path or sits inside one.
fn covers_forbidden_core_path(configured: &str) -> bool {
    // A parent component is refused outright: the loader cannot resolve it and the
    // runtime policy refuses it on the raw path. Everything else goes through the shared
    // component-aware matcher, so `crates/./octog-supervisor-tools/src` stays a valid
    // sibling while `crates/octog-supervisor/src` does not.
    configured.split(['/', '\\']).any(|segment| segment == "..")
        || crate::contracts::evolution_core::covers_forbidden_core_path(configured)
}

/// Makes a path absolute against the current directory when it is relative.
fn absolute(path: &Path) -> Result<PathBuf, ConfigError> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .map_err(|_| ConfigError::InvalidEvolutionConfig {
            field: "data_dir",
            reason: "cannot resolve a relative data directory",
        })
}

/// Removes `.` components and resolves `..` lexically, without touching the file system.
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Whether `root` or any ancestor up to the file-system root carries a `.git` entry, which
/// means the directory lies inside a Git work tree.
fn inside_git_work_tree(root: &Path) -> bool {
    let mut current = Some(root);
    while let Some(directory) = current {
        if directory.join(".git").exists() {
            return true;
        }
        current = directory.parent();
    }
    false
}

fn evolution_error(field: &'static str, reason: &'static str) -> ConfigError {
    ConfigError::InvalidEvolutionConfig { field, reason }
}

/// Parses the strict `[evolution]`, `[evolution.tool]` and `[evolution.core]` tables.
///
/// Returns `None` when no evolution table is present. Paths are returned as written and
/// resolved against the data directory by [`Config::resolve_evolution_paths`].
pub fn evolution_from_toml(input: &str) -> Result<Option<EvolutionSettings>, ConfigError> {
    let mut evolution_tables = input
        .lines()
        .map(|line| strip_comment(line).trim())
        .filter(|line| line.starts_with("[evolution"));
    let Some(first_table) = evolution_tables.next() else {
        return Ok(None);
    };
    if !is_evolution_table(first_table) || evolution_tables.any(|line| !is_evolution_table(line)) {
        return Err(evolution_error("table", "unknown evolution table"));
    }
    let mut values: BTreeMap<String, RawValue> = BTreeMap::new();
    let mut allowed_paths = None;
    let mut current_section = "";
    for original in input.lines() {
        let line = strip_comment(original).trim();
        if line.is_empty() {
            continue;
        }
        if line == "[[signal_sources]]" {
            current_section = "";
            continue;
        }
        if line.starts_with('[') {
            current_section = if is_evolution_table(line) { line } else { "" };
            continue;
        }
        if current_section.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(evolution_error("entry", "expected field = value"));
        };
        let key = key.trim();
        let full_key = format!("{}.{}", current_section.trim_matches(['[', ']']), key);
        let known = matches!(
            full_key.as_str(),
            "evolution.skills_dir"
                | "evolution.audit_repo_dir"
                | "evolution.tools_registry"
                | "evolution.worktree_root"
                | "evolution.tool.cpu_count"
                | "evolution.tool.memory_bytes"
                | "evolution.tool.process_limit"
                | "evolution.tool.timeout_millis"
                | "evolution.core.stable_commit"
                | "evolution.core.allowed_paths"
                | "evolution.core.gate_timeout_millis"
                | "evolution.core.worktree_retention_millis"
        );
        if !known {
            return Err(evolution_error("field", "unknown evolution field"));
        }
        if full_key == "evolution.core.allowed_paths" {
            if allowed_paths.is_some() {
                return Err(evolution_error("allowed_paths", "duplicate field"));
            }
            let Some(paths) = parse_string_list(value.trim()) else {
                return Err(evolution_error(
                    "allowed_paths",
                    "must be an array of strings",
                ));
            };
            allowed_paths = Some(paths);
            continue;
        }
        if values.contains_key(&full_key) {
            return Err(evolution_error("field", "duplicate evolution field"));
        }
        let Some(parsed) = parse_raw_value(value.trim()) else {
            return Err(evolution_error("value", "invalid value type or syntax"));
        };
        values.insert(full_key, parsed);
    }
    let cpu_count = evolution_float(&mut values, "evolution.tool.cpu_count")?;
    if !(cpu_count.is_finite() && cpu_count > 0.0) {
        return Err(evolution_error("cpu_count", "must be a positive number"));
    }
    let memory_bytes = evolution_integer(&mut values, "evolution.tool.memory_bytes")?;
    let process_limit = u32::try_from(evolution_integer(
        &mut values,
        "evolution.tool.process_limit",
    )?)
    .map_err(|_| evolution_error("process_limit", "value is too large"))?;
    let timeout_millis = evolution_integer(&mut values, "evolution.tool.timeout_millis")?;
    if memory_bytes == 0 {
        return Err(evolution_error(
            "memory_bytes",
            "must be a positive integer",
        ));
    }
    if timeout_millis == 0 {
        return Err(evolution_error(
            "timeout_millis",
            "must be a positive integer",
        ));
    }
    let stable_commit = evolution_string(&mut values, "evolution.core.stable_commit")?;
    if !is_sha256_hex(&stable_commit) {
        return Err(evolution_error(
            "stable_commit",
            "must be 40 hex characters",
        ));
    }
    let allowed_paths = allowed_paths
        .ok_or_else(|| evolution_error("allowed_paths", "missing required evolution field"))?;
    if allowed_paths.is_empty() {
        return Err(evolution_error("allowed_paths", "must not be empty"));
    }
    if allowed_paths
        .iter()
        .any(|path| path.trim().is_empty() || covers_forbidden_core_path(path))
    {
        return Err(evolution_error(
            "allowed_paths",
            "must not contain a Supervisor path",
        ));
    }
    Ok(Some(EvolutionSettings {
        skills_dir: PathBuf::from(evolution_string(&mut values, "evolution.skills_dir")?),
        audit_repo_dir: PathBuf::from(evolution_string(&mut values, "evolution.audit_repo_dir")?),
        tools_registry: PathBuf::from(evolution_string(&mut values, "evolution.tools_registry")?),
        worktree_root: PathBuf::from(evolution_string(&mut values, "evolution.worktree_root")?),
        tool: EvolutionToolSettings {
            cpu_count,
            memory_bytes,
            process_limit,
            timeout_millis,
        },
        core: EvolutionCoreSettings {
            stable_commit,
            allowed_paths,
            gate_timeout_millis: evolution_integer(
                &mut values,
                "evolution.core.gate_timeout_millis",
            )?,
            worktree_retention_millis: evolution_integer(
                &mut values,
                "evolution.core.worktree_retention_millis",
            )?,
        },
    }))
}

fn evolution_string(
    values: &mut BTreeMap<String, RawValue>,
    name: &'static str,
) -> Result<String, ConfigError> {
    match values.remove(name) {
        Some(RawValue::String(value)) => Ok(value),
        Some(_) => Err(evolution_error("value", "expected a string")),
        None => Err(evolution_error("field", "missing required evolution field")),
    }
}

fn evolution_integer(
    values: &mut BTreeMap<String, RawValue>,
    name: &'static str,
) -> Result<u64, ConfigError> {
    match values.remove(name) {
        Some(RawValue::Integer(value)) => Ok(value),
        Some(_) => Err(evolution_error("value", "expected an integer")),
        None => Err(evolution_error("field", "missing required evolution field")),
    }
}

fn evolution_float(
    values: &mut BTreeMap<String, RawValue>,
    name: &'static str,
) -> Result<f64, ConfigError> {
    match values.remove(name) {
        Some(RawValue::Float(value)) => Ok(value),
        Some(RawValue::Integer(value)) => Ok(value as f64),
        Some(_) => Err(evolution_error("value", "expected a decimal number")),
        None => Err(evolution_error("field", "missing required evolution field")),
    }
}

fn is_evolution_table(line: &str) -> bool {
    matches!(
        line,
        "[evolution]" | "[evolution.tool]" | "[evolution.core]"
    )
}

/// Parses `[agent_defaults] workspace_plugin_paths = ["…", …]` from the settings file.
///
/// The table accepts exactly one key; any other key or value form is rejected instead of being
/// ignored, so a misspelt path list never silently enables nothing (RFC 0006 §3.3).
pub fn agent_defaults_from_toml(input: &str) -> Result<Vec<PathBuf>, ConfigError> {
    let mut paths = None;
    let mut inside = false;
    for logical in logical_lines(input) {
        let line = logical.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            inside = line == "[agent_defaults]";
            continue;
        }
        if !inside {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(agent_defaults_error("entry", "expected field = value"));
        };
        // `agent_dir` and the `standing_authorization_*` keys are parsed by their own
        // parsers; they are accepted here so the table tolerates every declared key.
        let key = key.trim();
        if key == "agent_dir" || key.starts_with("standing_authorization_") {
            continue;
        }
        if key != "workspace_plugin_paths" {
            return Err(agent_defaults_error("field", "unknown field"));
        }
        if paths.is_some() {
            return Err(agent_defaults_error("field", "duplicate field"));
        }
        let Some(list) = parse_string_list(value.trim()) else {
            return Err(agent_defaults_error(
                "workspace_plugin_paths",
                "expected an array of strings",
            ));
        };
        if list.iter().any(|path| path.trim().is_empty()) {
            return Err(agent_defaults_error(
                "workspace_plugin_paths",
                "paths must not be empty",
            ));
        }
        if list
            .iter()
            .any(|path| list.iter().filter(|other| *other == path).count() > 1)
        {
            return Err(agent_defaults_error(
                "workspace_plugin_paths",
                "duplicate path",
            ));
        }
        paths = Some(list.into_iter().map(PathBuf::from).collect());
    }
    Ok(paths.unwrap_or_default())
}

pub(super) fn agent_defaults_from_file(path: Option<&OsStr>) -> Result<Vec<PathBuf>, ConfigError> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let bytes = std::fs::read(path).map_err(|_| agent_defaults_error("file", "cannot be read"))?;
    let input =
        String::from_utf8(bytes).map_err(|_| agent_defaults_error("file", "must be UTF-8"))?;
    agent_defaults_from_toml(&input)
}

/// Parses `[agent_defaults] agent_dir = "<dir>"` from the settings file.
///
/// The agent directory is where the declared peers a `sys_session_*` tool may start live
/// (RFC 0006 §1.1). The key is optional; when absent no peer is spawnable and every
/// `sys_session_send` / `sys_session_create` is refused as an unknown agent. The directory
/// itself is validated by the composition root when the orchestrator is built, not here.
pub fn agent_dir_from_toml(input: &str) -> Result<Option<PathBuf>, ConfigError> {
    let mut agent_dir = None;
    let mut inside = false;
    for logical in logical_lines(input) {
        let line = logical.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            inside = line == "[agent_defaults]";
            continue;
        }
        if !inside {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(agent_defaults_error("entry", "expected field = value"));
        };
        if key.trim() != "agent_dir" {
            continue;
        }
        if agent_dir.is_some() {
            return Err(agent_defaults_error("field", "duplicate field"));
        }
        let end = quoted_string_end(value.trim())
            .ok_or_else(|| agent_defaults_error("agent_dir", "expected a quoted path"))?;
        match parse_raw_value(&value.trim()[..end]) {
            Some(RawValue::String(text)) if !text.trim().is_empty() => {
                agent_dir = Some(PathBuf::from(text));
            }
            _ => {
                return Err(agent_defaults_error(
                    "agent_dir",
                    "expected a non-empty path",
                ));
            }
        }
    }
    Ok(agent_dir)
}

/// The operator standing authorization declared under `[agent_defaults]` (RFC 0006 §1.3, §2.3).
///
/// Declared as three flat keys that must appear together: `standing_authorization_purpose`
/// (`implement` / `review` / `explore` / `search`), `standing_authorization_tools` (an array
/// of normalized tool names) and `standing_authorization_ttl_secs`. Without all three no
/// standing authorization exists and no `sys_session_*` dispatch is allowed (fail-closed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandingAuthorizationSettings {
    /// Purpose category of the grant.
    pub purpose: String,
    /// Exact tool set, in declaration order.
    pub tools: Vec<String>,
    /// Lifetime of the grant, in seconds.
    pub ttl_secs: u64,
}

/// Parses the three `standing_authorization_*` keys of `[agent_defaults]`.
pub fn standing_authorization_from_toml(
    input: &str,
) -> Result<Option<StandingAuthorizationSettings>, ConfigError> {
    let mut purpose = None;
    let mut tools = None;
    let mut ttl = None;
    let mut inside = false;
    for logical in logical_lines(input) {
        let line = logical.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            inside = line == "[agent_defaults]";
            continue;
        }
        if !inside {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "standing_authorization_purpose" => {
                if purpose.is_some() {
                    return Err(agent_defaults_error("field", "duplicate field"));
                }
                let end = quoted_string_end(value).ok_or_else(|| {
                    agent_defaults_error(
                        "standing_authorization_purpose",
                        "expected a quoted purpose",
                    )
                })?;
                match parse_raw_value(&value[..end]) {
                    Some(RawValue::String(text)) if !text.trim().is_empty() => {
                        purpose = Some(text);
                    }
                    _ => {
                        return Err(agent_defaults_error(
                            "standing_authorization_purpose",
                            "expected a quoted purpose",
                        ));
                    }
                }
            }
            "standing_authorization_tools" => {
                if tools.is_some() {
                    return Err(agent_defaults_error("field", "duplicate field"));
                }
                let list = parse_string_list(value).ok_or_else(|| {
                    agent_defaults_error(
                        "standing_authorization_tools",
                        "expected an array of strings",
                    )
                })?;
                if list.is_empty() || list.iter().any(|tool| tool.trim().is_empty()) {
                    return Err(agent_defaults_error(
                        "standing_authorization_tools",
                        "expected a non-empty array of tool names",
                    ));
                }
                tools = Some(list);
            }
            "standing_authorization_ttl_secs" => {
                if ttl.is_some() {
                    return Err(agent_defaults_error("field", "duplicate field"));
                }
                match parse_raw_value(value) {
                    Some(RawValue::Integer(secs)) if secs > 0 => ttl = Some(secs),
                    _ => {
                        return Err(agent_defaults_error(
                            "standing_authorization_ttl_secs",
                            "expected a positive integer",
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    match (purpose, tools, ttl) {
        (None, None, None) => Ok(None),
        (Some(purpose), Some(tools), Some(ttl_secs)) => Ok(Some(StandingAuthorizationSettings {
            purpose,
            tools,
            ttl_secs,
        })),
        _ => Err(agent_defaults_error(
            "standing_authorization",
            "purpose, tools and ttl_secs must be declared together",
        )),
    }
}
pub(super) fn agent_dir_from_file(path: Option<&OsStr>) -> Result<Option<PathBuf>, ConfigError> {
    let Some(path) = path else {
        return Ok(None);
    };
    let bytes = std::fs::read(path).map_err(|_| agent_defaults_error("file", "cannot be read"))?;
    let input =
        String::from_utf8(bytes).map_err(|_| agent_defaults_error("file", "must be UTF-8"))?;
    agent_dir_from_toml(&input)
}

pub(super) fn standing_authorization_from_file(
    path: Option<&OsStr>,
) -> Result<Option<StandingAuthorizationSettings>, ConfigError> {
    let Some(path) = path else {
        return Ok(None);
    };
    let bytes = std::fs::read(path).map_err(|_| agent_defaults_error("file", "cannot be read"))?;
    let input =
        String::from_utf8(bytes).map_err(|_| agent_defaults_error("file", "must be UTF-8"))?;
    standing_authorization_from_toml(&input)
}
fn agent_defaults_error(field: &'static str, reason: &'static str) -> ConfigError {
    ConfigError::InvalidAgentDefaults { field, reason }
}

/// Parses a single-line array of basic or literal TOML strings.
fn parse_string_list(value: &str) -> Option<Vec<String>> {
    let inner = value.strip_prefix('[')?.strip_suffix(']')?.trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    let mut strings = Vec::new();
    let mut rest = inner;
    loop {
        rest = rest.trim_start();
        let end = quoted_string_end(rest)?;
        match parse_raw_value(&rest[..end])? {
            RawValue::String(text) => strings.push(text),
            _ => return None,
        }
        rest = rest[end..].trim_start();
        if rest.is_empty() {
            return Some(strings);
        }
        // TOML permits a trailing comma before the closing bracket.
        if let Some(after) = rest.strip_prefix(',') {
            if after.trim().is_empty() {
                return Some(strings);
            }
            rest = after;
            continue;
        }
        rest = rest.strip_prefix(',')?;
    }
}

/// Joins physical lines into TOML logical lines.
///
/// A value may span physical lines while square brackets are open outside a string (an array
/// of paths is naturally written one per line). Comments are stripped per physical line, which
/// is safe because `strip_comment` is quote-aware. The result therefore never carries a
/// comment into the array, and a `#` inside a quoted path is preserved.
fn logical_lines(input: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut pending: Option<String> = None;
    for original in input.lines() {
        let stripped = strip_comment(original);
        match pending.take() {
            None => {
                if brackets_open(stripped) {
                    pending = Some(stripped.trim_end().to_string());
                } else {
                    lines.push(stripped.to_string());
                }
            }
            Some(mut joined) => {
                joined.push(' ');
                joined.push_str(stripped.trim());
                if brackets_open(&joined) {
                    pending = Some(joined);
                } else {
                    lines.push(joined);
                }
            }
        }
    }
    if let Some(unterminated) = pending {
        // An unclosed array reaches the parser as-is and is rejected there with the field name.
        lines.push(unterminated);
    }
    lines
}

/// Whether `line` has more `[` than `]` outside quoted strings.
fn brackets_open(line: &str) -> bool {
    let mut depth: i32 = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for character in line.chars() {
        if let Some(active) = quote {
            if active == '"' && escaped {
                escaped = false;
            } else if active == '"' && character == '\\' {
                escaped = true;
            } else if active == character {
                quote = None;
            }
            continue;
        }
        match character {
            '"' | '\'' => quote = Some(character),
            '[' => depth += 1,
            ']' => depth -= 1,
            _ => {}
        }
    }
    depth > 0
}

/// Length of the quoted string that starts `text`, including both quotes.
fn quoted_string_end(text: &str) -> Option<usize> {
    let quote = text.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let mut escaped = false;
    for (index, character) in text.char_indices().skip(1) {
        if quote == '"' && escaped {
            escaped = false;
        } else if quote == '"' && character == '\\' {
            escaped = true;
        } else if character == quote {
            return Some(index + character.len_utf8());
        }
    }
    None
}
#[derive(Debug)]
enum RawValue {
    String(String),
    Integer(u64),
    Float(f64),
}

type RawEntry = BTreeMap<String, RawValue>;

/// Parses the deliberately small TOML surface without adding a TOML dependency to Phase 19.
/// Basic and literal single-line strings, decimal integers, comments and array tables are
/// accepted; every other table or value form is rejected instead of being silently ignored.
pub fn signal_sources_from_toml(input: &str) -> Result<Vec<SignalSourceSettings>, ConfigError> {
    let mut entries = Vec::new();
    let mut current: Option<(RawEntry, Option<(String, String)>)> = None;
    let mut in_notification_policy = false;
    for original in input.lines() {
        let line = strip_comment(original).trim();
        if line.is_empty() {
            continue;
        }
        if line == "[[signal_sources]]" {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            current = Some((RawEntry::new(), None));
            in_notification_policy = false;
            continue;
        }
        if line == "[notification_policy]"
            || line == "[notification_policy.quiet_hours]"
            || is_evolution_table(line)
            || line == "[agent_defaults]"
        {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            in_notification_policy = true;
            continue;
        }
        if line.starts_with('[') {
            return Err(source_error("<unknown>", "table", "unsupported table"));
        }
        if in_notification_policy {
            continue;
        }
        let Some((entry, deferred_error)) = current.as_mut() else {
            return Err(source_error(
                "<unknown>",
                "table",
                "fields must follow a [[signal_sources]] header",
            ));
        };
        let Some((key, value)) = line.split_once('=') else {
            defer_entry_error(deferred_error, "entry", "expected field = value");
            continue;
        };
        let key = key.trim();
        if key.is_empty()
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            defer_entry_error(deferred_error, "field", "invalid field name");
            continue;
        }
        if entry.contains_key(key) {
            defer_entry_error(deferred_error, key, "duplicate field");
            continue;
        }
        let Some(value) = parse_raw_value(value.trim()) else {
            defer_entry_error(deferred_error, key, "invalid value type or syntax");
            continue;
        };
        entry.insert(key.to_string(), value);
    }
    if let Some(entry) = current {
        entries.push(entry);
    }
    let sources = entries
        .iter()
        .map(|(entry, deferred_error)| {
            if let Some((field, reason)) = deferred_error {
                return Err(source_error(entry_id(entry), field, reason));
            }
            settings_from_raw(entry)
        })
        .collect::<Result<Vec<_>, _>>()?;
    validate_unique_sources(&sources)?;
    Ok(sources)
}

fn defer_entry_error(error: &mut Option<(String, String)>, field: &str, reason: &str) {
    if error.is_none() {
        *error = Some((field.to_string(), reason.to_string()));
    }
}

fn signal_config_from_file(
    path: Option<&OsStr>,
) -> Result<(Vec<SignalSourceSettings>, NotificationPolicyConfig), ConfigError> {
    let Some(path) = path else {
        return Ok((Vec::new(), NotificationPolicyConfig::default()));
    };
    let bytes = std::fs::read(path).map_err(|_| ConfigError::InvalidSignalSourceFile {
        reason: "file cannot be read",
    })?;
    let input = String::from_utf8(bytes).map_err(|_| ConfigError::InvalidSignalSourceFile {
        reason: "file must be UTF-8",
    })?;
    Ok((
        signal_sources_from_toml(&input)?,
        notification_policy_from_toml(&input)?,
    ))
}

/// Parses the evolution tables of the same settings file as [signal_config_from_file].
fn signal_sources_file_evolution(
    path: Option<&OsStr>,
) -> Result<Option<EvolutionSettings>, ConfigError> {
    let Some(path) = path else {
        return Ok(None);
    };
    let bytes = std::fs::read(path).map_err(|_| ConfigError::InvalidSignalSourceFile {
        reason: "file cannot be read",
    })?;
    let input = String::from_utf8(bytes).map_err(|_| ConfigError::InvalidSignalSourceFile {
        reason: "file must be UTF-8",
    })?;
    evolution_from_toml(&input)
}

fn strip_comment(line: &str) -> &str {
    let mut quote = None;
    let mut escaped = false;
    for (index, character) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, character) {
            (Some('"'), '\\') => escaped = true,
            (Some(active), current) if active == current => quote = None,
            (None, '"' | '\'') => quote = Some(character),
            (None, '#') => return &line[..index],
            _ => {}
        }
    }
    line
}

fn parse_raw_value(value: &str) -> Option<RawValue> {
    if value.starts_with('"') {
        return parse_basic_string(value).map(RawValue::String);
    }
    if value.starts_with('\'') && value.ends_with('\'') && value.len() >= 2 {
        let inner = &value[1..value.len() - 1];
        if !inner.contains('\'') && !inner.contains(['\n', '\r']) {
            return Some(RawValue::String(inner.to_string()));
        }
        return None;
    }
    if let Some((whole, fraction)) = value.split_once('.') {
        if !whole.is_empty()
            && !fraction.is_empty()
            && whole
                .bytes()
                .chain(fraction.bytes())
                .all(|byte| byte.is_ascii_digit())
        {
            return value.parse().ok().map(RawValue::Float);
        }
        return None;
    }
    if (value.len() > 1 && value.starts_with('0'))
        || value.starts_with('_')
        || value.ends_with('_')
        || value.contains("__")
        || value
            .split('_')
            .any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }
    let digits = value.replace('_', "");
    digits.parse().ok().map(RawValue::Integer)
}

fn parse_basic_string(value: &str) -> Option<String> {
    let mut normalised = String::with_capacity(value.len());
    let mut characters = value.chars();
    while let Some(character) = characters.next() {
        if character != '\\' {
            if character == '\u{7f}' {
                return None;
            }
            normalised.push(character);
            continue;
        }
        match characters.next() {
            Some('U') => {
                let digits = characters.by_ref().take(8).collect::<String>();
                if digits.len() != 8 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return None;
                }
                let scalar = u32::from_str_radix(&digits, 16).ok()?;
                if scalar <= 0xffff {
                    if (0xd800..=0xdfff).contains(&scalar) {
                        return None;
                    }
                    normalised.push_str(&format!("\\u{scalar:04x}"));
                } else if scalar <= 0x10ffff {
                    let supplementary = scalar - 0x10000;
                    let high = 0xd800 + (supplementary >> 10);
                    let low = 0xdc00 + (supplementary & 0x3ff);
                    normalised.push_str(&format!("\\u{high:04x}\\u{low:04x}"));
                } else {
                    return None;
                }
            }
            Some('u') => {
                let digits = characters.by_ref().take(4).collect::<String>();
                if digits.len() != 4 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return None;
                }
                let scalar = u32::from_str_radix(&digits, 16).ok()?;
                if (0xd800..=0xdfff).contains(&scalar) {
                    return None;
                }
                normalised.push_str("\\u");
                normalised.push_str(&digits);
            }
            Some('/') => return None,
            Some(escaped) => {
                normalised.push('\\');
                normalised.push(escaped);
            }
            None => normalised.push('\\'),
        }
    }
    serde_json::from_str(&normalised).ok()
}

fn settings_from_raw(entry: &RawEntry) -> Result<SignalSourceSettings, ConfigError> {
    let id = match entry.get("id") {
        Some(RawValue::String(id)) => validated_id(id)?,
        Some(_) => return Err(source_error("<invalid>", "id", "must be a string")),
        None => return Err(source_error("<unknown>", "id", "required field is missing")),
    };
    let label = id.as_str();
    let kind = match required_string(entry, "kind", label)? {
        "directory" => SignalSourceKind::Directory,
        "feed" => SignalSourceKind::Feed,
        _ => return Err(source_error(label, "kind", "must be directory or feed")),
    };
    let common = ["id", "kind"];
    let directory = [
        "root",
        "max_files_per_poll",
        "max_file_bytes",
        "max_total_bytes",
        "max_dir_entries_per_poll",
        "max_depth",
    ];
    let feed = ["feed_url", "max_body_bytes"];
    let mut allowed_fields = common.to_vec();
    allowed_fields.extend_from_slice(match kind {
        SignalSourceKind::Directory => &directory,
        SignalSourceKind::Feed => &feed,
    });
    allowed_fields.push("urgency");
    allowed_fields.sort_unstable();
    for field in entry.keys() {
        if allowed_fields.binary_search(&field.as_str()).is_err() {
            return Err(source_error(label, field, "unknown or inapplicable field"));
        }
    }
    let mut settings = match kind {
        SignalSourceKind::Directory => {
            SignalSourceSettings::directory(label, required_string(entry, "root", label)?)?
        }
        SignalSourceKind::Feed => {
            SignalSourceSettings::feed(label, required_string(entry, "feed_url", label)?)?
        }
    };
    settings.max_files_per_poll = optional_integer(entry, "max_files_per_poll", label)?
        .unwrap_or(settings.max_files_per_poll as u64)
        .try_into()
        .map_err(|_| source_error(label, "max_files_per_poll", "value is too large"))?;
    settings.max_file_bytes =
        optional_integer(entry, "max_file_bytes", label)?.unwrap_or(settings.max_file_bytes);
    settings.max_total_bytes =
        optional_integer(entry, "max_total_bytes", label)?.unwrap_or(settings.max_total_bytes);
    settings.max_dir_entries_per_poll = optional_integer(entry, "max_dir_entries_per_poll", label)?
        .unwrap_or(settings.max_dir_entries_per_poll as u64)
        .try_into()
        .map_err(|_| source_error(label, "max_dir_entries_per_poll", "value is too large"))?;
    settings.max_depth = optional_integer(entry, "max_depth", label)?
        .unwrap_or(settings.max_depth as u64)
        .try_into()
        .map_err(|_| source_error(label, "max_depth", "value is too large"))?;
    settings.max_body_bytes = optional_integer(entry, "max_body_bytes", label)?
        .unwrap_or(settings.max_body_bytes as u64)
        .try_into()
        .map_err(|_| source_error(label, "max_body_bytes", "value is too large"))?;
    for (field, value) in [
        ("max_files_per_poll", settings.max_files_per_poll as u64),
        ("max_file_bytes", settings.max_file_bytes),
        ("max_total_bytes", settings.max_total_bytes),
        (
            "max_dir_entries_per_poll",
            settings.max_dir_entries_per_poll as u64,
        ),
        ("max_depth", settings.max_depth as u64),
        ("max_body_bytes", settings.max_body_bytes as u64),
    ] {
        if value == 0 {
            return Err(source_error(label, field, "must be a positive integer"));
        }
    }
    if settings.max_depth > 64 {
        return Err(source_error(label, "max_depth", "must be within 1..=64"));
    }
    settings.urgency = match optional_string(entry, "urgency", label)? {
        Some("normal") => Urgency::Normal,
        Some("urgent") => Urgency::Urgent,
        Some(_) => return Err(source_error(label, "urgency", "must be normal or urgent")),
        None => Urgency::Normal,
    };
    Ok(settings)
}

fn required_string<'a>(entry: &'a RawEntry, field: &str, id: &str) -> Result<&'a str, ConfigError> {
    match entry.get(field) {
        Some(RawValue::String(value)) => Ok(value),
        Some(_) => Err(source_error(id, field, "must be a string")),
        None => Err(source_error(id, field, "required field is missing")),
    }
}

fn optional_integer(entry: &RawEntry, field: &str, id: &str) -> Result<Option<u64>, ConfigError> {
    match entry.get(field) {
        Some(RawValue::Integer(value)) => Ok(Some(*value)),
        Some(_) => Err(source_error(id, field, "must be a positive integer")),
        None => Ok(None),
    }
}

fn optional_string<'a>(
    entry: &'a RawEntry,
    field: &str,
    id: &str,
) -> Result<Option<&'a str>, ConfigError> {
    match entry.get(field) {
        Some(RawValue::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(source_error(id, field, "must be a string")),
        None => Ok(None),
    }
}

/// Parses the deliberately small RFC 0246 TOML surface without adding a TOML dependency.
pub fn notification_policy_from_toml(input: &str) -> Result<NotificationPolicyConfig, ConfigError> {
    let mut integer_values = BTreeMap::new();
    let mut string_values = BTreeMap::new();
    let mut current_section = String::new();
    for original in input.lines() {
        let line = strip_comment(original).trim();
        if line.is_empty() {
            continue;
        }
        if line == "[notification_policy]" || line == "[notification_policy.quiet_hours]" {
            current_section = line
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_string();
            continue;
        }
        if line == "[[signal_sources]]" {
            current_section = "signal_sources".to_string();
            continue;
        }
        if is_evolution_table(line) {
            current_section = "evolution".to_string();
            continue;
        }
        if line == "[agent_defaults]" {
            current_section = "agent_defaults".to_string();
            continue;
        }
        if line.starts_with('[') {
            return Err(notification_policy_error(
                "table",
                "only notification_policy tables are supported",
            ));
        }
        if current_section.is_empty() {
            return Err(notification_policy_error(
                "table",
                "fields must follow a notification_policy table",
            ));
        }
        if matches!(
            current_section.as_str(),
            "signal_sources" | "evolution" | "agent_defaults"
        ) {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(notification_policy_error("entry", "expected field = value"));
        };
        let key = key.trim();
        if key.is_empty()
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(notification_policy_error("field", "invalid field name"));
        }
        let full_key = format!("{current_section}.{key}");
        let expects_integer = matches!(
            full_key.as_str(),
            "notification_policy.normal_delta"
                | "notification_policy.urgent_delta"
                | "notification_policy.dismiss_penalty"
                | "notification_policy.min_delta"
                | "notification_policy.threshold"
                | "notification_policy.priority_cap"
                | "notification_policy.cooldown_secs"
                | "notification_policy.daily_quota"
        );
        let expects_string = matches!(
            full_key.as_str(),
            "notification_policy.quiet_hours.start"
                | "notification_policy.quiet_hours.end"
                | "notification_policy.quiet_hours.utc_offset"
        );
        if !expects_integer && !expects_string {
            return Err(notification_policy_error("field", "unknown field"));
        }
        if integer_values.contains_key(&full_key) || string_values.contains_key(&full_key) {
            return Err(notification_policy_error("field", "duplicate field"));
        }
        match parse_raw_value(value.trim()) {
            Some(RawValue::Integer(number)) if expects_integer => {
                integer_values.insert(full_key, number);
            }
            Some(RawValue::String(text)) if expects_string => {
                string_values.insert(full_key, text);
            }
            _ => {
                return Err(notification_policy_error(
                    "value",
                    "invalid value type or syntax",
                ));
            }
        }
    }

    let mut config = NotificationPolicyConfig::default();
    for (field, target) in [
        ("normal_delta", &mut config.normal_delta),
        ("urgent_delta", &mut config.urgent_delta),
        ("dismiss_penalty", &mut config.dismiss_penalty),
        ("min_delta", &mut config.min_delta),
        ("threshold", &mut config.threshold),
        ("priority_cap", &mut config.priority_cap),
    ] {
        if let Some(value) = integer_values.get(format!("notification_policy.{field}").as_str()) {
            *target = u32::try_from(*value)
                .map_err(|_| notification_policy_error(field, "value is too large"))?;
        }
    }
    if let Some(value) = integer_values.get("notification_policy.cooldown_secs") {
        config.cooldown_millis = (*value)
            .checked_mul(1000)
            .ok_or_else(|| notification_policy_error("cooldown_secs", "value is too large"))?;
    }
    if let Some(value) = integer_values.get("notification_policy.daily_quota") {
        config.daily_quota = *value;
    }
    if let Some(value) = string_values.get("notification_policy.quiet_hours.start") {
        config.quiet_hours.start_minute = parse_minute_of_day(value)?;
    }
    if let Some(value) = string_values.get("notification_policy.quiet_hours.end") {
        config.quiet_hours.end_minute = parse_minute_of_day(value)?;
    }
    if let Some(value) = string_values.get("notification_policy.quiet_hours.utc_offset") {
        config.quiet_hours.utc_offset_minutes = parse_utc_offset(value)?;
    }
    config.validate().map_err(notice_config_error)?;
    Ok(config)
}

fn parse_minute_of_day(value: &str) -> Result<u32, ConfigError> {
    let mut parts = value.split(':');
    let hour = parse_two_digit_field(parts.next(), 0, 23)
        .ok_or_else(|| notification_policy_error("quiet_hours.time", "must be HH:MM"))?;
    let minute = parse_two_digit_field(parts.next(), 0, 59)
        .ok_or_else(|| notification_policy_error("quiet_hours.time", "must be HH:MM"))?;
    if parts.next().is_some() {
        return Err(notification_policy_error(
            "quiet_hours.time",
            "must be HH:MM",
        ));
    }
    Ok(hour * 60 + minute)
}

fn parse_two_digit_field(value: Option<&str>, minimum: u32, maximum: u32) -> Option<u32> {
    let value = value?;
    if value.len() != 2 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let parsed = value.parse::<u32>().ok()?;
    (parsed >= minimum && parsed <= maximum).then_some(parsed)
}

fn parse_utc_offset(value: &str) -> Result<i32, ConfigError> {
    let (sign_digits, multiplier) = if let Some(rest) = value.strip_prefix('+') {
        (rest, 1)
    } else if let Some(rest) = value.strip_prefix('-') {
        (rest, -1)
    } else {
        return Err(notification_policy_error(
            "quiet_hours.utc_offset",
            "must be +HH:MM or -HH:MM",
        ));
    };
    let mut parts = sign_digits.split(':');
    let hour = parse_two_digit_field(parts.next(), 0, 14).ok_or_else(|| {
        notification_policy_error("quiet_hours.utc_offset", "must be +HH:MM or -HH:MM")
    })?;
    let minute = parse_two_digit_field(parts.next(), 0, 59).ok_or_else(|| {
        notification_policy_error("quiet_hours.utc_offset", "must be +HH:MM or -HH:MM")
    })?;
    if parts.next().is_some() {
        return Err(notification_policy_error(
            "quiet_hours.utc_offset",
            "must be +HH:MM or -HH:MM",
        ));
    }
    let minutes = hour * 60 + minute;
    if minutes > 14 * 60 {
        return Err(notification_policy_error(
            "quiet_hours.utc_offset",
            "must be within 14 hours",
        ));
    }
    Ok(multiplier * minutes as i32)
}

fn notice_config_error(error: crate::contracts::notices::NoticeError) -> ConfigError {
    ConfigError::InvalidNotificationPolicy {
        field: error.field(),
        reason: error.reason(),
    }
}

fn notification_policy_error(field: &'static str, reason: &'static str) -> ConfigError {
    ConfigError::InvalidNotificationPolicy { field, reason }
}

fn validated_id(value: &str) -> Result<SignalSourceId, ConfigError> {
    SignalSourceId::new(value)
        .map_err(|_| source_error("<invalid>", "id", "must match [a-z0-9_-]{1,64}"))
}

fn validate_unique_sources(sources: &[SignalSourceSettings]) -> Result<(), ConfigError> {
    let mut ids = BTreeSet::new();
    for source in sources {
        if !ids.insert(source.id.as_str()) {
            return Err(source_error(
                source.id.as_str(),
                "id",
                "duplicate source id",
            ));
        }
    }
    Ok(())
}

fn entry_id(entry: &RawEntry) -> &str {
    match entry.get("id") {
        Some(RawValue::String(id)) if SignalSourceId::new(id).is_ok() => id,
        _ => "<unknown>",
    }
}

fn source_error(id: &str, field: &str, reason: &str) -> ConfigError {
    ConfigError::InvalidSignalSource {
        id: id.to_string(),
        field: field.to_string(),
        reason: reason.to_string(),
    }
}

/// Parses service settings with the environment injected for deterministic tests.
pub fn service_config_from_values(
    bind: Option<&str>,
    shutdown_timeout_ms: Option<&str>,
) -> Result<ServiceConfig, ConfigError> {
    let bind = match bind.map(str::trim).filter(|value| !value.is_empty()) {
        None => ServiceConfig::default().bind(),
        Some(value) => value
            .parse()
            .map_err(|_| ConfigError::InvalidServiceConfig {
                reason: format!("{ENV_SERVICE_BIND} is not a valid socket address"),
            })?,
    };
    let timeout = match shutdown_timeout_ms
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        None => ServiceConfig::default().shutdown_timeout(),
        Some(value) => {
            let millis: u64 = value
                .parse()
                .map_err(|_| ConfigError::InvalidServiceConfig {
                    reason: format!(
                        "{ENV_SERVICE_SHUTDOWN_TIMEOUT_MS} is not a non-negative integer"
                    ),
                })?;
            Duration::from_millis(millis)
        }
    };
    ServiceConfig::new(bind, timeout)
}

/// [`Config::from_env`]'s engine section with the environment injected, so the rules above can be
/// tested without mutating the process environment.
///
/// `None`, an empty value and a whitespace-only value all mean "not configured": routing falls
/// back to [`EngineRouting::default`], and a fallback Track stays disabled. A value that is present
/// but malformed is an error instead of a silent default, because a typo in an engine id would
/// otherwise only surface when a Session is created.
pub fn engine_config_from_values(
    chat: Option<&str>,
    task: Option<&str>,
    fallback_chat: Option<&str>,
    fallback_task: Option<&str>,
) -> Result<(EngineRouting, FallbackPolicy), ConfigError> {
    let defaults = EngineRouting::default();
    let chat = parse_engine_id(ENV_ENGINE_CHAT, chat)?;
    let task = parse_engine_id(ENV_ENGINE_TASK, task)?;
    let routing = EngineRouting::new(
        chat.unwrap_or_else(|| defaults.chat().to_string()),
        task.unwrap_or_else(|| defaults.task().to_string()),
    );
    let fallback = FallbackPolicy::new(
        parse_engine_id(ENV_ENGINE_FALLBACK_CHAT, fallback_chat)?,
        parse_engine_id(ENV_ENGINE_FALLBACK_TASK, fallback_task)?,
    );
    Ok((routing, fallback))
}

/// [`Config::from_env`]'s model-provider section with the environment injected.
///
/// Both the endpoint and the model must be present: an endpoint without a model (or the reverse)
/// is a half-configured provider that could only fail later, so it is rejected here instead of
/// registering an engine that cannot serve a single turn.
pub fn llm_engine_from_values(
    base_url: Option<&str>,
    model: Option<&str>,
    api_key_env: Option<&str>,
    provider: Option<&str>,
) -> Result<Option<LlmSettings>, ConfigError> {
    let base_url = base_url.map(str::trim).filter(|value| !value.is_empty());
    let model = model.map(str::trim).filter(|value| !value.is_empty());

    let configured = match (base_url, model) {
        (None, None) => return Ok(None),
        (Some(_), None) => {
            return Err(ConfigError::IncompleteLlmConfig {
                missing: ENV_LLM_MODEL,
            });
        }
        (None, Some(_)) => {
            return Err(ConfigError::IncompleteLlmConfig {
                missing: ENV_LLM_BASE_URL,
            });
        }
        (Some(base_url), Some(model)) => (base_url, model),
    };

    let provider = match provider.map(str::trim).filter(|value| !value.is_empty()) {
        None | Some("openai") => "openai",
        Some("openai-compatible") => "openai-compatible",
        Some(other) => {
            return Err(ConfigError::InvalidLlmProvider {
                value: other.to_string(),
            });
        }
    };

    Ok(Some(LlmSettings {
        base_url: configured.0.to_string(),
        model: configured.1.to_string(),
        api_key_env: api_key_env
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        provider: provider.to_string(),
    }))
}

/// Validates one optional engine id.
///
/// Returns `Ok(None)` when the value is absent or empty, and a [`ConfigError`] when it is present
/// but not `<acp|llm>:<name>`.
fn parse_engine_id(env: &'static str, value: Option<&str>) -> Result<Option<String>, ConfigError> {
    let Some(raw) = value.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    if EngineKind::from_id(raw).is_none() {
        return Err(ConfigError::InvalidEngineId {
            env,
            value: raw.to_string(),
        });
    }
    Ok(Some(raw.to_string()))
}

/// Default data directory: `~/.octog/workspace`.
///
/// Note that `workspace/` inside the repository is only a local development placeholder and is
/// **not** the production default.
pub fn default_data_dir() -> Result<PathBuf, ConfigError> {
    default_data_dir_from(
        std::env::var_os("HOME").as_deref(),
        std::env::var_os("USERPROFILE").as_deref(),
    )
}

/// [`default_data_dir`] with the environment injected, so the platform rules can be tested.
///
/// The order differs per platform, and so does what counts as absolute:
///
/// - Windows: `USERPROFILE` first. Git Bash exports `HOME=/c/Users/<name>`, which on Windows is
///   *not* an absolute path (no drive), so `HOME/.octog/workspace` would resolve against the
///   current drive instead of the user's profile.
/// - POSIX: `HOME` first; `USERPROFILE` is only a compatibility fallback for environments that
///   borrow the Windows variable.
///
/// A candidate that is present but not absolute is skipped rather than silently joined, so a
/// wrong `HOME` never turns the data directory into a path relative to the working directory.
pub fn default_data_dir_from(
    home: Option<&OsStr>,
    userprofile: Option<&OsStr>,
) -> Result<PathBuf, ConfigError> {
    default_octog_home(home, userprofile).map(|home| home.join("workspace"))
}

/// User plugins share the platform-specific home lookup, independent of the service data dir.
pub(super) fn user_plugin_dir() -> Option<PathBuf> {
    std::env::var_os("OCTOG_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            default_octog_home(
                std::env::var_os("HOME").as_deref(),
                std::env::var_os("USERPROFILE").as_deref(),
            )
            .ok()
        })
        .map(|home| home.join("plugins"))
}

fn default_octog_home(
    home: Option<&OsStr>,
    userprofile: Option<&OsStr>,
) -> Result<PathBuf, ConfigError> {
    let candidates: [(&'static str, Option<&OsStr>); 2] = if cfg!(windows) {
        [("USERPROFILE", userprofile), ("HOME", home)]
    } else {
        [("HOME", home), ("USERPROFILE", userprofile)]
    };

    let mut rejected: Option<(&'static str, String)> = None;
    for (env, value) in candidates {
        let Some(value) = value.filter(|value| !value.is_empty()) else {
            continue;
        };
        let path = PathBuf::from(value);
        if path.is_absolute() {
            return Ok(path.join(".octog"));
        }
        rejected.get_or_insert((env, path.to_string_lossy().into_owned()));
    }

    match rejected {
        Some((env, path)) => Err(ConfigError::RelativeHome { env, path }),
        None => Err(ConfigError::NoHome),
    }
}

/// Configuration loading errors.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    /// The `[agent_defaults]` table violates RFC 0006 §2.6 item 3 and must stop startup.
    #[error("invalid agent defaults configuration: {field}: {reason}")]
    InvalidAgentDefaults {
        /// Field or table defect.
        field: &'static str,
        /// Non-sensitive validation reason.
        reason: &'static str,
    },
    /// The configured signal source file cannot be loaded. The path is deliberately omitted.
    #[error("invalid signal source configuration file: {reason}")]
    InvalidSignalSourceFile {
        /// Non-sensitive loading failure.
        reason: &'static str,
    },
    /// A signal source table violates the strict RFC 0229 schema. Values are never included.
    #[error("invalid signal source {id}: {field}: {reason}")]
    InvalidSignalSource {
        /// Validated identifier, or a fixed placeholder for a missing/invalid identifier.
        id: String,
        /// Field or table defect.
        field: String,
        /// Non-sensitive validation reason.
        reason: String,
    },
    /// The quiet-gate table violates RFC 0246 and must stop startup before any watcher runs.
    #[error("invalid quiet gate configuration: {field}: {reason}")]
    InvalidNotificationPolicy {
        /// Field or table defect.
        field: &'static str,
        /// Non-sensitive validation reason.
        reason: &'static str,
    },
    /// Neither `HOME` nor `USERPROFILE` is set.
    #[error("cannot determine home directory: neither HOME nor USERPROFILE is set")]
    NoHome,
    /// A home variable is set but does not denote an absolute path.
    #[error("home directory from {env} is not an absolute path: {path}")]
    RelativeHome {
        /// Name of the environment variable that was rejected.
        env: &'static str,
        /// The rejected value, for the operator to recognise.
        path: String,
    },
    /// An engine id does not follow `<acp|llm>:<name>`.
    #[error("{env} does not hold a valid engine id: {value}")]
    InvalidEngineId {
        /// Name of the environment variable that was rejected.
        env: &'static str,
        /// The rejected value, for the operator to recognise.
        value: String,
    },
    /// The model-provider endpoint and model were not given together.
    #[error("model-provider configuration is incomplete: {missing} is not set")]
    IncompleteLlmConfig {
        /// The environment variable that is missing.
        missing: &'static str,
    },
    /// `OCTOG_LLM_PROVIDER` holds an unknown dialect.
    #[error("OCTOG_LLM_PROVIDER must be `openai` or `openai-compatible`, found {value}")]
    InvalidLlmProvider {
        /// The rejected value.
        value: String,
    },
    /// Service lifecycle configuration is invalid.
    #[error("invalid service configuration: {reason}")]
    InvalidServiceConfig {
        /// Why the configuration was rejected.
        reason: String,
    },
    /// The `[evolution]` tables violate RFC 0268 section 6 and must stop startup.
    #[error("invalid evolution configuration: {field}: {reason}")]
    InvalidEvolutionConfig {
        /// Field or table defect. Values are never included.
        field: &'static str,
        /// Non-sensitive validation reason.
        reason: &'static str,
    },
}
/// LlmSettings needs an engine id without depending on the kernel type's full API.
impl LlmSettings {
    fn engine_id(&self, name: &str) -> String {
        format!(
            "{}:{name}",
            crate::kernel::routing::llm_engine_id(&self.provider)
        )
    }
}

/// Provider names become part of an engine id, so they cannot be empty.
fn provider_name_or_default(name: &str) -> &str {
    if name.trim().is_empty() { "chat" } else { name }
}

/// Applies provider-derived defaults without rewriting explicitly configured Track ids.
fn apply_llm_defaults(
    mut routing: EngineRouting,
    chat: Option<String>,
    task: Option<String>,
) -> EngineRouting {
    if let Some(chat) = chat {
        routing = EngineRouting::new(chat, routing.task().to_string());
    }
    if let Some(task) = task {
        routing = EngineRouting::new(routing.chat().to_string(), task);
    }
    routing
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 0006 §2.6 item 3: the operator allowlist key lives in the shared settings file and the
    /// three strict parsers of that file must all tolerate the table.
    #[test]
    fn agent_defaults_workspace_plugin_paths_are_parsed_and_tolerated() {
        let input = "[agent_defaults]\nworkspace_plugin_paths = ['ws/a', \"ws/b\"]\n[[signal_sources]]\nid='docs'\nkind='feed'\nfeed_url='https://example.com/feed.json'\n";
        let paths = agent_defaults_from_toml(input).expect("agent defaults");
        assert_eq!(paths, vec![PathBuf::from("ws/a"), PathBuf::from("ws/b")]);
        signal_sources_from_toml(input).expect("signal sources tolerate the table");
        notification_policy_from_toml(input).expect("notification policy tolerates the table");
        assert!(agent_defaults_from_toml("").unwrap().is_empty());
    }

    #[test]
    fn agent_defaults_rejects_unknown_duplicate_and_malformed_entries() {
        for (input, field) in [
            ("[agent_defaults]\nenable_all = true\n", "field"),
            (
                "[agent_defaults]\nworkspace_plugin_paths = []\nworkspace_plugin_paths = []\n",
                "field",
            ),
            (
                "[agent_defaults]\nworkspace_plugin_paths = 'ws'\n",
                "workspace_plugin_paths",
            ),
            (
                "[agent_defaults]\nworkspace_plugin_paths = ['']\n",
                "workspace_plugin_paths",
            ),
            (
                "[agent_defaults]\nworkspace_plugin_paths = ['p', \"p\"]\n",
                "workspace_plugin_paths",
            ),
            ("[agent_defaults]\nbroken\n", "entry"),
        ] {
            match agent_defaults_from_toml(input) {
                Err(ConfigError::InvalidAgentDefaults { field: found, .. }) => {
                    assert_eq!(found, field, "{input}")
                }
                other => panic!("{input}: {other:?}"),
            }
        }
    }

    /// Review P2 (round 5): TOML arrays may span lines and end with a comma; comments inside the
    /// array are stripped, a `#` inside a quoted path is not.
    #[test]
    fn agent_defaults_accepts_multiline_arrays() {
        let input = "[agent_defaults]\nworkspace_plugin_paths = [\n    \"/ws/.octog/plugins/pi\",   # pi\n    '/ws/.octog/plugins/a#b',\n    \"/ws/codex\",\n]\n[[signal_sources]]\nid='docs'\nkind='feed'\nfeed_url='https://example.com/feed.json'\n";
        let paths = agent_defaults_from_toml(input).expect("multiline array");
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/ws/.octog/plugins/pi"),
                PathBuf::from("/ws/.octog/plugins/a#b"),
                PathBuf::from("/ws/codex"),
            ]
        );
        // The other strict parsers of the shared file still accept it.
        signal_sources_from_toml(input).expect("signal sources");
        notification_policy_from_toml(input).expect("notification policy");

        let no_trailing = "[agent_defaults]\nworkspace_plugin_paths = [\n  \"a\",\n  \"b\"\n]\n";
        assert_eq!(
            agent_defaults_from_toml(no_trailing).unwrap(),
            vec![PathBuf::from("a"), PathBuf::from("b")]
        );
        let trailing = "[agent_defaults]\nworkspace_plugin_paths = [\"a\",]\n";
        assert_eq!(
            agent_defaults_from_toml(trailing).unwrap(),
            vec![PathBuf::from("a")]
        );
    }

    #[test]
    fn agent_defaults_rejects_an_unclosed_multiline_array() {
        let input = "[agent_defaults]\nworkspace_plugin_paths = [\n  \"a\",\n  \"b\",\n";
        match agent_defaults_from_toml(input) {
            Err(ConfigError::InvalidAgentDefaults {
                field: "workspace_plugin_paths",
                ..
            }) => {}
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn signal_source_file_is_loaded_and_validated() {
        let directory = tempfile::TempDir::new().expect("tempdir");
        let path = directory.path().join("signals.toml");
        std::fs::write(
            &path,
            "[[signal_sources]]\nid='docs'\nkind='feed'\nfeed_url='https://example.com/feed.json'",
        )
        .expect("write signal source file");
        let (sources, _) = signal_config_from_file(Some(path.as_os_str())).expect("load sources");
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].id(), &SignalSourceId::new("docs").expect("id"));
        assert!(
            signal_config_from_file(None)
                .expect("unset file")
                .0
                .is_empty()
        );
    }

    #[test]
    fn signal_source_file_failures_do_not_leak_the_path() {
        let directory = tempfile::TempDir::new().expect("tempdir");
        let secret = directory.path().join("private-signal-sources.toml");
        let missing = signal_config_from_file(Some(secret.as_os_str()))
            .expect_err("missing file")
            .to_string();
        assert!(!missing.contains("private-signal-sources"), "{missing}");

        std::fs::write(&secret, [0xff, 0xfe]).expect("write non-UTF-8 file");
        let invalid = signal_config_from_file(Some(secret.as_os_str()))
            .expect_err("non-UTF-8 file")
            .to_string();
        assert!(invalid.contains("UTF-8"), "{invalid}");
        assert!(!invalid.contains("private-signal-sources"), "{invalid}");
    }

    #[test]
    fn toml_basic_strings_support_eight_digit_unicode_escapes() {
        let sources = signal_sources_from_toml(
            "[[signal_sources]]\nid='emoji'\nkind='directory'\nroot=\"/tmp/\\U0001F600\"",
        )
        .expect("TOML Unicode escape");
        assert_eq!(sources[0].root.as_deref(), Some("/tmp/😀"));
        assert!(
            signal_sources_from_toml(
                "[[signal_sources]]\nid='bad'\nkind='directory'\nroot=\"/tmp/\\U0000D800\"",
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod notification_policy_config_tests {
    use super::*;

    #[test]
    fn parses_defaults_and_signal_source_urgency() {
        let config = notification_policy_from_toml(
            "[notification_policy]\nthreshold = 61\n\n[notification_policy.quiet_hours]\nstart = \"22:00\"\nend = \"07:00\"\nutc_offset = \"-05:00\"",
        )
        .expect("valid quiet gate configuration");
        assert_eq!(config.threshold, 61);
        assert_eq!(config.quiet_hours.start_minute, 22 * 60);
        assert_eq!(config.quiet_hours.end_minute, 7 * 60);
        assert_eq!(config.quiet_hours.utc_offset_minutes, -5 * 60);

        let sources = signal_sources_from_toml(
            "[[signal_sources]]\nid='docs'\nkind='feed'\nfeed_url='https://example.com/feed.json'\nurgency='urgent'",
        )
        .expect("valid sources");
        assert_eq!(sources[0].urgency(), Urgency::Urgent);
    }

    #[test]
    fn rejects_malformed_values_and_startup_boundaries() {
        let cases = [
            "[notification_policy]\nthreshold = -1",
            "[notification_policy]\ndaily_quota = 0",
            "[notification_policy]\ncooldown_secs = 0",
            "[notification_policy]\ncooldown_secs = 9223372036854776",
            "[notification_policy]\nmin_delta = 0",
            "[notification_policy]\nnormal_delta = 99999999999",
            "[notification_policy]\nnormal_delta = 0\n[notification_policy.quiet_hours]\nstart = \"22:30\"\nend = \"07:30\"\nutc_offset = \"+08:00\"",
            "[notification_policy.quiet_hours]\nutc_offset = \"Asia/Shanghai\"",
            "[notification_policy.quiet_hours]\nutc_offset = \"+14:01\"",
            "[notification_policy.quiet_hours]\nutc_offset = \"\"",
            "[notification_policy.quiet_hours]\nutc_offset = \"＋08:00\"",
            "[notification_policy]\nthrehold = 60",
            "[notification_policy.quiet_hours]\nstrt = \"22:30\"",
            "[notification_policy]\nthreshold = \"60\"",
            "[notification_policy.quiet_hours]\nstart = 23",
        ];
        for input in cases {
            assert!(notification_policy_from_toml(input).is_err(), "{input}");
        }
    }

    #[test]
    fn config_startup_calls_the_validator() {
        let config = NotificationPolicyConfig {
            threshold: 0,
            ..NotificationPolicyConfig::default()
        };
        let error = Config::new("data")
            .with_notification_policy(config)
            .expect_err("invalid config must fail startup");
        assert!(matches!(
            error,
            ConfigError::InvalidNotificationPolicy { .. }
        ));
    }

    #[test]
    fn production_file_loads_sources_and_non_default_notification_policy() {
        let directory = tempfile::TempDir::new().expect("tempdir");
        let path = directory.path().join("signals.toml");
        std::fs::write(
            &path,
            "[[signal_sources]]\nid='docs'\nkind='feed'\nfeed_url='https://example.com/feed.json'\n\n[notification_policy]\nthreshold=61\ndismiss_penalty=30\n\n[notification_policy.quiet_hours]\nstart='22:00'\nend='23:59'\nutc_offset='-05:00'",
        )
        .expect("write runtime config");
        let (sources, notification_policy) =
            signal_config_from_file(Some(path.as_os_str())).expect("load runtime config");
        assert_eq!(sources.len(), 1);
        assert_eq!(notification_policy.threshold, 61);
        assert_eq!(notification_policy.dismiss_penalty, 30);
        assert_eq!(notification_policy.quiet_hours.end_minute, 23 * 60 + 59);
        assert_eq!(notification_policy.quiet_hours.utc_offset_minutes, -5 * 60);
    }
}

#[cfg(test)]
mod evolution_tests {
    use super::*;

    const STABLE_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    fn toml(extra: &str) -> String {
        format!(
            "[[signal_sources]]\nid='docs'\nkind='feed'\nfeed_url='https://example.com/feed.json'\n\
             [notification_policy]\nthreshold = 3\n\
             [evolution]\nskills_dir = \"skills\"\naudit_repo_dir = \"evolution-audit\"\n\
             tools_registry = \"tools/registry.json\"\nworktree_root = \"worktrees\"\n\
             [evolution.tool]\ncpu_count = 1.5\nmemory_bytes = 268435456\nprocess_limit = 128\n\
             timeout_millis = 120000\n\
             [evolution.core]\nstable_commit = \"{STABLE_COMMIT}\"\n\
             allowed_paths = [\"src/runtime/\", 'docs/']\n\
             gate_timeout_millis = 1800000\nworktree_retention_millis = 604800000\n{extra}"
        )
    }

    fn load(input: &str) -> Result<Config, ConfigError> {
        Config::new(tempfile::TempDir::new().expect("tempdir").path())
            .with_signal_sources_toml(input)
    }

    fn invalid(input: &str) -> ConfigError {
        load(input).expect_err("configuration must be rejected")
    }

    #[test]
    fn evolution_settings_are_parsed_and_resolved_inside_data_dir() {
        let data_dir = tempfile::TempDir::new().expect("tempdir");
        let config = Config::new(data_dir.path())
            .with_signal_sources_toml(&toml(""))
            .expect("valid configuration");
        assert_eq!(config.signal_sources().len(), 1);
        let evolution = config.evolution().expect("evolution settings");
        assert_eq!(evolution.skills_dir(), Path::new("skills"));
        assert_eq!(evolution.audit_repo_dir(), Path::new("evolution-audit"));
        assert_eq!(evolution.tools_registry(), Path::new("tools/registry.json"));
        assert_eq!(evolution.worktree_root(), Path::new("worktrees"));
        assert_eq!(evolution.tool().cpu_count(), 1.5);
        assert_eq!(evolution.tool().memory_bytes(), 268_435_456);
        assert_eq!(evolution.tool().process_limit(), 128);
        assert_eq!(evolution.tool().timeout_millis(), 120_000);
        assert_eq!(evolution.core().stable_commit(), STABLE_COMMIT);
        assert_eq!(evolution.core().allowed_paths(), ["src/runtime/", "docs/"]);
        assert_eq!(evolution.core().gate_timeout_millis(), 1_800_000);
        assert_eq!(evolution.core().worktree_retention_millis(), 604_800_000);
    }

    #[test]
    fn evolution_table_is_optional() {
        let config =
            load("[[signal_sources]]\nid='docs'\nkind='feed'\nfeed_url='https://e.com/f'\n")
                .expect("configuration without evolution");
        assert!(config.evolution().is_none());
    }

    #[test]
    fn evolution_tables_may_precede_signal_sources() {
        let input = "[evolution]\nskills_dir = \"skills\"\naudit_repo_dir = \"audit\"\n\
                     tools_registry = \"registry.json\"\nworktree_root = \"worktrees\"\n\
                     [evolution.tool]\ncpu_count = 1\nmemory_bytes = 1\nprocess_limit = 1\n\
                     timeout_millis = 1\n[evolution.core]\nstable_commit = \"0123456789abcdef0123456789abcdef01234567\"\n\
                     allowed_paths = ['crates/x/']\ngate_timeout_millis = 1\n\
                     worktree_retention_millis = 1\n\
                     [[signal_sources]]\nid='docs'\nkind='feed'\nfeed_url='https://e.com/f'\n";
        let config = load(input).expect("evolution before signal sources");
        assert_eq!(config.signal_sources().len(), 1);
        assert_eq!(
            config.evolution().expect("evolution settings").skills_dir(),
            Path::new("skills")
        );
    }

    #[test]
    fn paths_outside_data_dir_are_rejected() {
        let error =
            invalid(&toml("").replace("skills_dir = \"skills\"", "skills_dir = \"../skills\""));
        assert_eq!(
            error,
            ConfigError::InvalidEvolutionConfig {
                field: "skills_dir",
                reason: "must resolve inside the data directory",
            }
        );
        let error = invalid(&toml("").replace(
            "audit_repo_dir = \"evolution-audit\"",
            "audit_repo_dir = \"a/../../escape\"",
        ));
        assert_eq!(
            error,
            ConfigError::InvalidEvolutionConfig {
                field: "audit_repo_dir",
                reason: "must resolve inside the data directory",
            }
        );
        let error = invalid(&toml("").replace(
            "tools_registry = \"tools/registry.json\"",
            "tools_registry = \".\"",
        ));
        assert_eq!(
            error,
            ConfigError::InvalidEvolutionConfig {
                field: "tools_registry",
                reason: "must resolve inside the data directory",
            }
        );
        assert!(matches!(
            invalid(&toml("").replace(
                "worktree_root = \"worktrees\"",
                "worktree_root = \"/tmp/worktrees\""
            )),
            ConfigError::InvalidEvolutionConfig {
                field: "worktree_root",
                ..
            }
        ));
    }

    #[test]
    fn unknown_or_missing_keys_are_rejected() {
        let error = invalid(&toml("\nunexpected = true\n"));
        assert_eq!(
            error,
            ConfigError::InvalidEvolutionConfig {
                field: "field",
                reason: "unknown evolution field",
            }
        );
        let error = invalid(&toml("").replace("cpu_count = 1.5\n", ""));
        assert_eq!(
            error,
            ConfigError::InvalidEvolutionConfig {
                field: "field",
                reason: "missing required evolution field",
            }
        );
        assert!(matches!(
            invalid(&toml("").replace("worktree_root = \"worktrees\"\n", "")),
            ConfigError::InvalidEvolutionConfig { .. }
        ));
        assert!(matches!(
            invalid(&toml("").replace("timeout_millis = 120000", "timeout_millis = \"soon\"")),
            ConfigError::InvalidEvolutionConfig { field: "value", .. }
        ));
        for (field, original, replacement) in [
            (
                "memory_bytes",
                "memory_bytes = 268435456",
                "memory_bytes = 0",
            ),
            (
                "timeout_millis",
                "timeout_millis = 120000",
                "timeout_millis = 0",
            ),
        ] {
            let error = invalid(&toml("").replace(original, replacement));
            assert_eq!(
                error,
                ConfigError::InvalidEvolutionConfig {
                    field,
                    reason: "must be a positive integer",
                }
            );
        }
    }

    #[test]
    fn unknown_evolution_subtable_rejected() {
        for table in [
            "[evolution.l4]",
            "[evolution.tool.extra]",
            "[evolution_extra]",
        ] {
            let error = invalid(&format!(
                "{}\n{table}\nstable_commit = \"{STABLE_COMMIT}\"\n",
                toml("")
            ));
            assert_eq!(
                error,
                ConfigError::InvalidEvolutionConfig {
                    field: "table",
                    reason: "unknown evolution table",
                },
                "{table}"
            );
            let error = invalid(&format!("{table}\nx = 1\n{}", toml("")));
            assert_eq!(
                error,
                ConfigError::InvalidEvolutionConfig {
                    field: "table",
                    reason: "unknown evolution table",
                },
                "{table} first"
            );
        }
    }

    #[test]
    fn bad_stable_commit_is_rejected() {
        for commit in ["", "abc", "0123456789ABCDEF0123456789ABCDEF01234567"] {
            let error = invalid(&toml("").replace(STABLE_COMMIT, commit));
            assert_eq!(
                error,
                ConfigError::InvalidEvolutionConfig {
                    field: "stable_commit",
                    reason: "must be 40 hex characters",
                }
            );
        }
    }

    #[test]
    fn supervisor_paths_in_allowed_paths_are_rejected() {
        for path in [
            "crates/octog-supervisor/src/lib.rs",
            "crates/octog-supervisor/",
            "crates/",
            "tools/archcheck/tests/fixtures/v55_phase21_allowlist",
            "tools/archcheck/tests/fixtures/v58_x",
            "tools/archcheck/tests/fixtures/v60_x",
            "tools/archcheck/tests/fixtures/",
            "crates\\octog-supervisor",
            "crates\\octog-supervisor\\src\\lib.rs",
            "Crates/Octog-Supervisor",
            "CRATES/OCTOG-SUPERVISOR/src/lib.rs",
            "docs/../Crates\\Octog-Supervisor",
            "crates/./octog-supervisor/src",
            "crates/octog-supervisor/../octog-supervisor",
        ] {
            let error = invalid(&toml("").replace(
                "allowed_paths = [\"src/runtime/\", 'docs/']",
                &format!("allowed_paths = ['{path}']"),
            ));
            assert_eq!(
                error,
                ConfigError::InvalidEvolutionConfig {
                    field: "allowed_paths",
                    reason: "must not contain a Supervisor path",
                },
                "{path}"
            );
        }
    }

    #[test]
    fn supervisor_siblings_survive_dot_segments_in_allowed_paths() {
        // Component-aware, like the runtime policy: a sibling crate and its dot-segment
        // forms load unchanged; only a component prefix of a forbidden path is refused.
        for path in [
            "crates/./octog-supervisor-tools/src",
            "crates/octog-supervisor-tools/./src",
            "Crates\\./Octog-Supervisor-Tools\\src",
        ] {
            let config = load(&toml("").replace(
                "allowed_paths = [\"src/runtime/\", 'docs/']",
                &format!("allowed_paths = ['{path}']"),
            ))
            .unwrap_or_else(|error| panic!("{path}: {error}"));
            assert_eq!(
                config
                    .evolution()
                    .expect("evolution")
                    .core()
                    .allowed_paths(),
                &[path.to_string()]
            );
        }
    }
    #[test]
    fn empty_allowed_paths_are_rejected() {
        for value in ["[]", "['']", ""] {
            let error = invalid(&toml("").replace(
                "allowed_paths = [\"src/runtime/\", 'docs/']",
                &format!("allowed_paths = {value}"),
            ));
            assert!(
                matches!(
                    error,
                    ConfigError::InvalidEvolutionConfig {
                        field: "allowed_paths",
                        ..
                    }
                ),
                "{value}: {error}"
            );
        }
    }

    #[test]
    fn worktree_root_inside_source_checkout_rejected() {
        let data_dir = tempfile::TempDir::new().expect("tempdir");
        std::fs::create_dir(data_dir.path().join(".git")).expect("mark data dir as a checkout");
        let error = Config::new(data_dir.path())
            .with_signal_sources_toml(&toml(""))
            .expect_err("a checkout cannot host the Worktree root");
        assert_eq!(
            error,
            ConfigError::InvalidEvolutionConfig {
                field: "worktree_root",
                reason: "must be outside every Git work tree",
            }
        );
    }

    #[test]
    fn worktree_root_outside_checkout_accepted() {
        let data_dir = tempfile::TempDir::new().expect("tempdir");
        let config = Config::new(data_dir.path())
            .with_signal_sources_toml(&toml(""))
            .expect("no checkout above the data directory");
        assert_eq!(
            config
                .evolution()
                .expect("evolution settings")
                .worktree_root(),
            Path::new("worktrees")
        );
    }

    #[test]
    fn data_dir_checkout_cannot_host_workspace_subdirectory() {
        let data_dir = tempfile::TempDir::new().expect("tempdir");
        std::fs::create_dir(data_dir.path().join("workspace")).expect("create workspace dir");
        std::fs::create_dir(data_dir.path().join(".git")).expect("mark data dir as a checkout");
        let error = Config::new(data_dir.path())
            .with_signal_sources_toml(&toml("").replace(
                "worktree_root = \"worktrees\"",
                "worktree_root = \"workspace\"",
            ))
            .expect_err("the ancestor checkout makes the workspace a Git work tree");
        assert_eq!(
            error,
            ConfigError::InvalidEvolutionConfig {
                field: "worktree_root",
                reason: "must be outside every Git work tree",
            }
        );
    }
}

#[test]
fn standing_authorization_is_parsed_as_three_keys() {
    let ok = "[agent_defaults]\nagent_dir = \"a\"\nstanding_authorization_purpose = \"review\"\nstanding_authorization_tools = [\"sys_read_inbox\", \"sys_os_shell\"]\nstanding_authorization_ttl_secs = 3600\n";
    let grant = standing_authorization_from_toml(ok)
        .expect("grant")
        .expect("declared");
    assert_eq!(grant.purpose, "review");
    assert_eq!(grant.tools, ["sys_read_inbox", "sys_os_shell"]);
    assert_eq!(grant.ttl_secs, 3600);
    assert!(
        standing_authorization_from_toml("[agent_defaults]\nagent_dir = \"a\"\n")
            .unwrap()
            .is_none()
    );
    // All three keys must be declared together.
    for partial in [
        "[agent_defaults]\nstanding_authorization_purpose = \"review\"\n",
        "[agent_defaults]\nstanding_authorization_purpose = \"review\"\nstanding_authorization_tools = [\"sys_read_inbox\"]\n",
        "[agent_defaults]\nstanding_authorization_tools = []\nstanding_authorization_purpose = \"review\"\nstanding_authorization_ttl_secs = 1\n",
        "[agent_defaults]\nstanding_authorization_purpose = \"review\"\nstanding_authorization_tools = [\"sys_read_inbox\"]\nstanding_authorization_ttl_secs = 0\n",
    ] {
        assert!(
            standing_authorization_from_toml(partial).is_err(),
            "{partial}"
        );
    }
}

#[test]
fn agent_dir_is_parsed_and_rejects_malformed_values() {
    let dir = agent_dir_from_toml(
        "[agent_defaults]\nagent_dir = \"/agents\"\nworkspace_plugin_paths = ['p']\n",
    )
    .unwrap()
    .expect("declared");
    assert_eq!(dir, PathBuf::from("/agents"));
    assert!(
        agent_dir_from_toml("[agent_defaults]\nworkspace_plugin_paths = ['p']\n")
            .unwrap()
            .is_none()
    );
    assert!(agent_dir_from_toml("[agent_defaults]\nagent_dir = \"\"\n").is_err());
    assert!(agent_dir_from_toml("[agent_defaults]\nagent_dir = 7\n").is_err());
    assert!(
        agent_dir_from_toml("[agent_defaults]\nagent_dir = \"a\"\nagent_dir = \"b\"\n").is_err()
    );
}

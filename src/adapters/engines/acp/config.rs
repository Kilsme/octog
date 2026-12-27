// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Launch configuration for one ACP agent (spec §5, RFC 0012 §4.3).
//!
//! The configuration is deliberately explicit: it lists the environment variables the agent may
//! see, where its profile lives and how long each phase may take. Nothing is inherited from the
//! host except the values of variables named here, so "what can this agent read" is answerable
//! from the configuration alone.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::process::Command;

use super::preset::{self, AcpPreset};
use crate::contracts::errors::{AgentError, EngineError};
use crate::contracts::harness::ReadinessReason;
use crate::contracts::ports::{PermissionMode, SessionOptions, SessionRole};

impl AcpPreset {
    /// Provider bindings follow the resolved engine, never the role or an untrusted alias.
    /// The two test-machine variables are the only opt-in credentials for declarative runs.
    pub(crate) fn run_key(&self) -> Option<(&'static str, &'static str)> {
        match self.engine_id {
            id if id == preset::CLAUDE_CODE.engine_id => {
                Some(("ANTHROPIC_API_KEY", "OCTOG_TEST_BRAIN_API_KEY"))
            }
            id if id == preset::CODEX.engine_id => {
                Some(("OPENAI_API_KEY", "OCTOG_TEST_WORKER_API_KEY"))
            }
            _ => None,
        }
    }

    /// Least-privileged mode for a startup probe. No probe needs workspace writes.
    pub(crate) fn probe_mode(&self) -> PermissionMode {
        if self.engine_id == preset::CODEX.engine_id {
            PermissionMode::ReadOnly
        } else {
            PermissionMode::Default
        }
    }

    /// A mode is meaningful only for its pinned bridge. Never fall back on rejection.
    pub(super) fn mode_id(&self, mode: PermissionMode) -> Option<&'static str> {
        match mode {
            PermissionMode::Default if self.engine_id == preset::CLAUDE_CODE.engine_id => {
                Some("default")
            }
            PermissionMode::ReadOnly if self.engine_id == preset::CODEX.engine_id => {
                Some("read-only")
            }
            PermissionMode::WorkspaceWrite if self.engine_id == preset::CODEX.engine_id => {
                Some("workspace-write")
            }
            _ => None,
        }
    }
}

pub(super) fn session_metadata(
    mode: PermissionMode,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    (mode == PermissionMode::Default).then(|| {
        serde_json::Map::from_iter([(
            "claudeCode".to_owned(),
            serde_json::json!({"options": {
                "settingSources": [],
                "settings": {"disableAllHooks": true},
                "allowDangerouslySkipPermissions": false
            }}),
        )])
    })
}

fn isolation_error() -> AgentError {
    EngineError::Admission(ReadinessReason::IsolationUnsupported).into()
}

/// A fresh, exclusive directory, never a previously configured user profile.
pub(crate) struct RunDirectory(PathBuf);

impl RunDirectory {
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    pub(crate) fn create() -> Result<Self, AgentError> {
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|_| isolation_error())?;
        let path =
            std::env::temp_dir().join(format!("octog-run-{:032x}", u128::from_le_bytes(nonce)));
        if !path.is_absolute() {
            return Err(isolation_error());
        }
        let builder = &mut std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(builder, 0o700);
        builder.create(&path).map_err(|_| isolation_error())?;
        Ok(Self(path))
    }
}

impl Drop for RunDirectory {
    fn drop(&mut self) {
        if std::fs::remove_dir_all(&self.0).is_err() {
            tracing::warn!("failed to clean up isolated session directory");
        }
    }
}

/// Environment variables copied from the host when present (spec §5 item 3).
///
/// `PATH` is required for `npx`-style launchers, the locale variables keep UTF-8 output stable,
/// and `TERM` is passed so agents that probe it do not emit control sequences for a terminal that
/// does not exist. Nothing else is inherited: in particular no API key, proxy or SSH agent socket.
const HOST_ENV_ALLOWLIST: &[&str] = &["PATH", "LANG", "LC_ALL", "TERM"];

/// Default handshake budget (spec §5 item 5).
const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Default budget for the child to exit on its own after stdin EOF (spec §5 item 9).
const DEFAULT_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// Default budget for one prompt turn.
const DEFAULT_PROMPT_TIMEOUT: Duration = Duration::from_secs(600);

/// One ACP agent's launch and timing configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpEngineConfig {
    // The isolation test observes session/new before set_mode can overwrite a user setting.
    #[cfg(all(test, windows))]
    pub(super) initial_mode: std::sync::Arc<std::sync::OnceLock<String>>,
    command: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    data_dir: PathBuf,
    profile_dir: Option<PathBuf>,
    isolated: bool,
    service: bool,
    service_cache: Option<PathBuf>,
    handshake_timeout: Duration,
    shutdown_grace: Duration,
    prompt_timeout: Duration,
    vendor: Option<String>,
}

impl AcpEngineConfig {
    /// Builds a configuration for `command`, with profiles under `data_dir`.
    pub fn new(command: impl Into<String>, data_dir: impl Into<PathBuf>) -> Self {
        Self {
            #[cfg(all(test, windows))]
            initial_mode: Default::default(),
            command: command.into(),
            args: Vec::new(),
            env: BTreeMap::new(),
            data_dir: data_dir.into(),
            profile_dir: None,
            isolated: false,
            service: false,
            service_cache: None,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            shutdown_grace: DEFAULT_SHUTDOWN_GRACE,
            prompt_timeout: DEFAULT_PROMPT_TIMEOUT,
            vendor: None,
        }
    }

    /// Declares the model vendor this harness serves (RFC 0006 D7).
    pub fn vendor(mut self, vendor: Option<String>) -> Self {
        self.vendor = vendor;
        self
    }

    /// The declared model vendor, if any.
    pub fn vendor_value(&self) -> Option<&str> {
        self.vendor.as_deref()
    }

    /// Appends one command-line argument.
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Appends command-line arguments.
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Releases one host environment variable to the child under the same name.
    pub fn env(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.env.insert(name.clone(), name);
        self
    }

    /// Releases host variable `host` to the child as `child_name`.
    pub fn env_as(mut self, child_name: impl Into<String>, host_name: impl Into<String>) -> Self {
        self.env.insert(child_name.into(), host_name.into());
        self
    }

    /// Uses `dir` as the agent's HOME instead of a per-agent directory under `data_dir`.
    ///
    /// Needed to reuse a profile that was authenticated in advance. The resolved path is logged at
    /// spawn time so "which profile did this agent see" is never a guess.
    pub fn profile_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.profile_dir = Some(dir.into());
        self
    }

    /// Overrides the handshake budget.
    pub fn handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Overrides the shutdown grace.
    pub fn shutdown_grace(mut self, grace: Duration) -> Self {
        self.shutdown_grace = grace;
        self
    }

    /// Overrides the per-turn prompt budget.
    pub fn prompt_timeout(mut self, timeout: Duration) -> Self {
        self.prompt_timeout = timeout;
        self
    }

    /// Command to launch.
    pub fn command(&self) -> &str {
        &self.command
    }

    /// Arguments passed to the command.
    pub fn arguments(&self) -> &[String] {
        &self.args
    }

    /// Environment variables released to the child, as `child name -> host name`.
    pub fn environment(&self) -> &BTreeMap<String, String> {
        &self.env
    }

    /// Handshake budget.
    pub fn handshake_timeout_value(&self) -> Duration {
        self.handshake_timeout
    }

    /// Grace period before escalating signals.
    pub fn shutdown_grace_value(&self) -> Duration {
        self.shutdown_grace
    }

    /// Per-turn prompt budget.
    pub fn prompt_timeout_value(&self) -> Duration {
        self.prompt_timeout
    }

    /// Directory used as the agent's HOME and as the base for `XDG_*`.
    pub fn profile_home(&self, engine_name: &str) -> PathBuf {
        match &self.profile_dir {
            Some(dir) => dir.clone(),
            None => self.data_dir.join("agents").join(engine_name).join("home"),
        }
    }

    /// Checks the configuration before any process is spawned.
    ///
    /// Failures are reported as [`EngineError::StartupFailed`] so the caller sees a configuration
    /// problem, not a mysterious agent crash later.
    pub fn validate(&self, engine_id: &str) -> Result<(), AgentError> {
        let fail = |reason: String| {
            Err(AgentError::Engine(EngineError::StartupFailed {
                engine: engine_id.to_string(),
                reason,
            }))
        };

        if self.command.trim().is_empty() {
            return fail("command is empty".to_string());
        }
        if self.handshake_timeout.is_zero() {
            return fail("handshake timeout must be greater than zero".to_string());
        }
        if self.shutdown_grace.is_zero() {
            return fail("shutdown grace must be greater than zero".to_string());
        }
        if self.prompt_timeout.is_zero() {
            return fail("prompt timeout must be greater than zero".to_string());
        }
        for (child_name, host_name) in &self.env {
            if !valid_env_name(child_name) {
                return fail(format!("`{child_name}` is not a valid environment name"));
            }
            if !valid_env_name(host_name) {
                return fail(format!("`{host_name}` is not a valid environment name"));
            }
        }
        Ok(())
    }

    /// The service router selects a concrete engine after its caller created the
    /// default options. Only this trusted construction path may bind that default.
    pub(super) fn for_service(mut self) -> Self {
        self.service = true;
        self
    }

    pub(super) fn is_isolated(&self) -> bool {
        self.isolated
    }

    /// Credentials never enter protocol messages. Only the isolated child receives the value.
    pub(super) fn has_provider_key(&self, engine: &str) -> bool {
        self.isolated
            && preset::PRESETS
                .iter()
                .find(|preset| preset.engine_id == engine)
                .and_then(AcpPreset::run_key)
                .is_some_and(|(target, _)| self.env.contains_key(target))
    }

    /// Bind safe defaults after routing. The generic transport has no declarative
    /// role mapping and cannot host a brain or a worker with an explicit sandbox.
    pub(super) fn prepare_session(
        &mut self,
        engine: &str,
        options: &mut SessionOptions,
    ) -> Result<Option<RunDirectory>, AgentError> {
        let unsupported = || EngineError::Admission(ReadinessReason::ModeUnsupported);
        let Some(preset) = preset::PRESETS.iter().find(|p| p.engine_id == engine) else {
            if options.role != SessionRole::Worker
                || options.permission_mode != PermissionMode::Default
            {
                return Err(unsupported().into());
            }
            return Ok(None);
        };
        if self.service && options.role == SessionRole::Worker {
            if options.permission_mode == PermissionMode::Default {
                options.permission_mode = preset.probe_mode();
            }
            // Reuse the package cache only, never the credentials or settings of a
            // persistent profile. An explicitly configured cache takes precedence.
            let home = self.profile_home(engine_id_suffix(engine));
            self.service_cache = Some(
                std::env::var_os("npm_config_cache")
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .unwrap_or_else(|| {
                        if cfg!(windows) {
                            home.join("AppData").join("Local").join("npm-cache")
                        } else {
                            home.join(".npm")
                        }
                    }),
            );
        }
        preset
            .mode_id(options.permission_mode)
            .ok_or_else(unsupported)?;
        self.isolate(engine).map(Some)
    }

    /// A run session never reuses a profile. Keep the guard until the process tree exits.
    pub(super) fn isolate(&mut self, engine: &str) -> Result<RunDirectory, AgentError> {
        // Restrict the destination names too: env_as otherwise overrides HOME, hooks or
        // bridge settings after env_clear (including case variants on Windows).
        if self.env.keys().any(|key| match key.as_str() {
            "npm_config_cache" => false,
            "ANTHROPIC_API_KEY" | "ANTHROPIC_BASE_URL" => {
                engine != super::preset::CLAUDE_CODE.engine_id
            }
            "OPENAI_API_KEY" | "OPENAI_BASE_URL" => engine != super::preset::CODEX.engine_id,
            _ => true,
        }) {
            return Err(isolation_error());
        }
        let dir = RunDirectory::create()?;
        prepare_profile(&dir.0).map_err(|_| isolation_error())?;
        if engine == super::preset::CODEX.engine_id {
            let home = dir.0.join("bridge");
            std::fs::create_dir(&home).map_err(|_| isolation_error())?;
            // Permission mode is set over ACP, never in the file.
            std::fs::write(home.join("config.toml"), b"# Isolated octog session\n")
                .map_err(|_| isolation_error())?;
        }
        self.profile_dir = Some(dir.0.clone());
        self.isolated = true;
        Ok(dir)
    }

    /// Builds the child command with a cleared environment and the explicit allowlist.
    ///
    /// `workdir` becomes the child's current directory and is also what the agent reports as the
    /// session's working directory.
    ///
    /// The command is resolved to a real file first. Spawning the configured string directly would
    /// hand `npx` to `CreateProcessW`, which appends only `.exe`; on Windows npm installs
    /// `npx.cmd`, so the launch fails on a host where the agent is plainly installed (spec §5.2).
    /// Resolving here also makes `health_check` and this path answer the same question.
    pub(crate) fn build_command(
        &self,
        engine_id: &str,
        workdir: &Path,
    ) -> Result<(Command, PathBuf), AgentError> {
        self.validate(engine_id)?;
        let profile = self.profile_home(engine_id_suffix(engine_id));
        prepare_profile(&profile).map_err(|reason| {
            AgentError::Engine(EngineError::StartupFailed {
                engine: engine_id.to_string(),
                reason,
            })
        })?;
        let executable = resolve_executable(&self.command).ok_or_else(|| {
            AgentError::Engine(EngineError::StartupFailed {
                engine: engine_id.to_string(),
                reason: format!("`{}` is not an executable file on PATH", self.command),
            })
        })?;

        let mut command = Command::new(&executable);
        command.args(&self.args);
        command.env_clear();
        command.current_dir(workdir);
        command.kill_on_drop(true);

        for name in HOST_ENV_ALLOWLIST {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command.env("HOME", &profile);
        for (child, sub) in [
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_CACHE_HOME", "cache"),
            ("XDG_DATA_HOME", "data"),
        ] {
            command.env(child, profile.join(sub));
        }
        command.env("TMPDIR", profile.join("tmp"));

        #[cfg(windows)]
        {
            // Windows CLIs do not read `HOME`: Node and npm resolve the profile from `USERPROFILE`
            // and the per-user directories from `APPDATA` / `LOCALAPPDATA`, so setting `HOME`
            // alone leaves `~/.claude`, `%APPDATA%\npm` and the temp directory shared with the
            // host (spec §5.2).
            command.env("USERPROFILE", &profile);
            command.env("APPDATA", profile.join("AppData").join("Roaming"));
            command.env("LOCALAPPDATA", profile.join("AppData").join("Local"));
            command.env("TEMP", profile.join("tmp"));
            command.env("TMP", profile.join("tmp"));
        }

        if self.isolated {
            // Only use the explicitly pre-warmed cache. Never install a missing bridge.
            command.env("npm_config_offline", "true");
            command.env("npm_config_ignore_scripts", "true");
            command.env("npm_config_logs_max", "0");
            if let Some(cache) = &self.service_cache {
                command.env("npm_config_cache", cache);
            }
            if engine_id == super::preset::CODEX.engine_id {
                command.env("CODEX_HOME", profile.join("bridge"));
            }
            #[cfg(windows)]
            if let Some(root) = std::env::var_os("SystemRoot") {
                command.env("SystemRoot", root);
            }
        }
        for (child_name, host_name) in &self.env {
            let value = std::env::var_os(host_name).ok_or_else(|| {
                AgentError::Engine(EngineError::StartupFailed {
                    engine: engine_id.to_string(),
                    reason: format!("environment variable `{host_name}` is not set"),
                })
            })?;
            command.env(child_name, value);
        }

        #[cfg(unix)]
        {
            // Own process group: the only way to signal the whole tree when the agent is launched
            // through a wrapper (`npx -> node`), which otherwise leaves an orphan behind.
            command.process_group(0);
        }

        Ok((command, profile))
    }
}

/// The `<name>` part of `<kind>:<name>`, used as the per-agent directory name.
fn engine_id_suffix(engine_id: &str) -> &str {
    engine_id
        .split_once(':')
        .map_or(engine_id, |(_, name)| name)
}

/// Resolves `command` to a file the platform can actually launch, without spawning anything.
///
/// A name containing a separator is used as given; a bare name is searched on `PATH`. Either way
/// the result must be an existing file and is returned as an absolute path: an explicit path
/// that names nothing is `None`, not a candidate that would only fail at `spawn()` (and would
/// make readiness report a launcher that is not there). On Windows every candidate is also
/// tried with the `PATHEXT` suffixes, because
/// `CreateProcessW` appends only `.exe` and npm ships `npx.cmd` — resolving `npx` alone would
/// report a perfectly installed agent as missing (spec §5.2).
pub fn resolve_executable(command: &str) -> Option<PathBuf> {
    match std::env::var_os("PATH") {
        Some(path) => resolve_executable_in(command, &path),
        None if names_a_path(command.trim()) => {
            resolve_executable_in(command, std::ffi::OsStr::new(""))
        }
        None => None,
    }
}

/// [`resolve_executable`] with the search path given by the caller.
fn resolve_executable_in(command: &str, search_path: &std::ffi::OsStr) -> Option<PathBuf> {
    let command = command.trim();
    if command.is_empty() {
        return None;
    }
    if names_a_path(command) {
        let named = Path::new(command);
        return launchable(named, false)
            .into_iter()
            .find(|candidate| is_launchable(candidate))
            .map(absolute);
    }
    std::env::split_paths(search_path)
        .flat_map(|dir| launchable(&dir.join(command), true))
        .find(|candidate| is_launchable(candidate))
        .map(absolute)
}

/// Makes a resolved launcher absolute against the process cwd.
///
/// The existence check runs against the octog process cwd, but the child is spawned with
/// `current_dir(workdir)`: a relative result would then name a different file, or nothing, at
/// spawn time, after readiness already reported the launcher as present. An explicit relative
/// path and a relative `PATH` entry are the same hazard.
fn absolute(candidate: PathBuf) -> PathBuf {
    std::path::absolute(&candidate).unwrap_or(candidate)
}

/// Whether `command` spells out a path rather than a bare name to look up on `PATH`.
///
/// The decision is made on the raw string: `Path::components()` normalises a leading `.` away,
/// so `./agent` would have a single component and be mistaken for a bare `agent` to search on
/// `PATH` — a launcher that is right there would then report as missing. Any separator
/// (`/`, `\`, or the platform's) means "use it as given".
fn names_a_path(command: &str) -> bool {
    command.chars().any(|character| {
        character == '/' || character == '\\' || std::path::is_separator(character)
    })
}

/// Whether `candidate` is a regular file the platform can execute.
///
/// `is_file()` alone is not enough on Unix: a 0644 file is a file, yet `execve` fails with
/// `EACCES`, and readiness would report a launcher that cannot start. Any execute bit counts;
/// whether *this* user is the one allowed is left to the kernel rather than re-derived here.
#[cfg(unix)]
fn is_launchable(candidate: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    candidate.is_file()
        && std::fs::metadata(candidate)
            .is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
}

/// Windows counterpart: a regular file with a launchable extension (already narrowed by
/// [`launchable`]); the operating system enforces ACLs at `CreateProcessW` time.
#[cfg(not(unix))]
fn is_launchable(candidate: &Path) -> bool {
    candidate.is_file()
}

/// `path` itself, plus on Windows the `PATHEXT` spellings of the same name.
///
/// PATH lookup prefers suffixed launchers because npm ships an extensionless `npx` shell
/// script beside `npx.cmd`; explicit paths keep the caller's spelling first.
fn launchable(path: &Path, prefer_suffixes: bool) -> Vec<PathBuf> {
    #[cfg(not(windows))]
    let _ = prefer_suffixes;
    #[cfg(windows)]
    let candidates = if path.extension().is_none() {
        let bare = path.to_path_buf();
        let mut suffixed = windows_path_ext()
            .into_iter()
            .map(|suffix| path.with_extension(suffix))
            .collect::<Vec<_>>();
        if prefer_suffixes {
            suffixed.push(bare);
            suffixed
        } else {
            suffixed.insert(0, bare);
            suffixed
        }
    } else {
        vec![path.to_path_buf()]
    };
    #[cfg(not(windows))]
    let candidates = vec![path.to_path_buf()];
    candidates
}

/// Extensions a Windows shell would try, from `PATHEXT`, without the leading dots.
#[cfg(windows)]
fn windows_path_ext() -> Vec<String> {
    let raw = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
    raw.split(';')
        .map(|suffix| suffix.trim().trim_start_matches('.').to_lowercase())
        .filter(|suffix| !suffix.is_empty())
        .collect()
}

/// Creates the isolated profile directories and restricts them to the owner.
fn prepare_profile(profile: &Path) -> Result<(), String> {
    let dirs = std::iter::once(profile.to_path_buf())
        .chain(["config", "cache", "data", "tmp"].map(|sub| profile.join(sub)))
        .chain(platform_profile_dirs(profile));
    for dir in dirs {
        std::fs::create_dir_all(&dir).map_err(|error| {
            format!("cannot create profile directory {}: {error}", dir.display())
        })?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::Permissions::from_mode(0o700);
        std::fs::set_permissions(profile, mode).map_err(|error| {
            format!(
                "cannot restrict profile directory {}: {error}",
                profile.display()
            )
        })?;
    }
    Ok(())
}

/// Extra directories the `build_command` variables point at on this platform.
///
/// They must exist before the agent starts: an agent that finds `%APPDATA%` missing picks a
/// writable location of its own, and the isolation silently stops applying.
#[cfg(windows)]
fn platform_profile_dirs(profile: &Path) -> Vec<PathBuf> {
    vec![
        profile.join("AppData").join("Roaming"),
        profile.join("AppData").join("Local"),
    ]
}

#[cfg(not(windows))]
fn platform_profile_dirs(_profile: &Path) -> Vec<PathBuf> {
    Vec::new()
}

/// Whether `name` is a portable environment variable name.
fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command that exists on every supported host, so resolution is not what is under test.
    const SHELL: &str = if cfg!(windows) { "cmd" } else { "sh" };

    #[test]
    fn runs_never_inherit_settings_or_share_bridge_homes() {
        let id = super::super::preset::CODEX.engine_id;
        let dir = tempfile::tempdir().unwrap();
        let config = AcpEngineConfig::new(SHELL, dir.path()).profile_dir(dir.path());
        for key in ["Home", "Codex_Home", "USERPROFILE", "NODE_OPTIONS"] {
            assert!(matches!(
                config.clone().env_as(key, "PATH").isolate(id),
                Err(AgentError::Engine(EngineError::Admission(
                    ReadinessReason::IsolationUnsupported
                )))
            ));
        }
        let mut first = config.clone();
        let guard = first.isolate(id).unwrap();
        let (command, profile) = first.build_command(id, dir.path()).unwrap();
        let home = env_of(&command, "CODEX_HOME").unwrap();
        assert_eq!(home, guard.0.join("bridge"));
        assert_eq!(env_of(&command, "HOME"), Some(guard.0.clone()));
        assert_eq!(env_of(&command, "npm_config_offline"), Some("true".into()));
        assert_eq!(
            std::fs::read_to_string(home.join("config.toml"))
                .unwrap()
                .trim(),
            "# Isolated octog session"
        );
        let second = config.clone().isolate(id).unwrap();
        assert_ne!(profile, second.0);
        drop(guard);
        assert!(!home.exists());
    }

    #[test]
    fn routed_defaults_preserve_isolation_and_only_reuse_the_package_cache() {
        let dir = tempfile::tempdir().unwrap();
        for preset in preset::PRESETS {
            let mut config = AcpEngineConfig::new(SHELL, dir.path()).for_service();
            let mut options = SessionOptions::default();
            let guard = config
                .prepare_session(preset.engine_id, &mut options)
                .unwrap()
                .unwrap();
            assert_eq!(options.permission_mode, preset.probe_mode());
            assert!(preset.mode_id(options.permission_mode).is_some());
            let (command, profile) = config.build_command(preset.engine_id, dir.path()).unwrap();
            assert_eq!(guard.path(), profile);
            let cache = env_of(&command, "npm_config_cache").unwrap();
            assert!(!cache.starts_with(profile));
            assert_eq!(env_of(&command, "npm_config_offline"), Some("true".into()));
        }
    }

    #[test]
    fn service_defaults_cannot_change_brain_options_or_admit_unknown_bridges() {
        let config = AcpEngineConfig::new(SHELL, ".");
        let mut brain = SessionOptions {
            role: SessionRole::Brain,
            ..SessionOptions::default()
        };
        assert!(
            config
                .clone()
                .for_service()
                .prepare_session(preset::CODEX.engine_id, &mut brain)
                .is_err()
        );
        assert_eq!(brain.permission_mode, PermissionMode::Default);
        assert!(
            config
                .clone()
                .prepare_session("acp:other", &mut brain)
                .is_err()
        );
        let mut ordinary = SessionOptions::default();
        assert!(
            config
                .clone()
                .prepare_session("acp:other", &mut ordinary)
                .unwrap()
                .is_none()
        );
        assert!(
            config
                .clone()
                .prepare_session(preset::CODEX.engine_id, &mut ordinary)
                .is_err()
        );
    }

    fn build(dir: &Path) -> (Command, PathBuf) {
        AcpEngineConfig::new(SHELL, dir)
            .build_command("acp:test", dir)
            .expect("the shell resolves")
    }

    fn env_of(command: &Command, name: &str) -> Option<PathBuf> {
        command
            .as_std()
            .get_envs()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .and_then(|(_, value)| value)
            .map(PathBuf::from)
    }

    /// The variables each platform's CLI actually reads must point inside the profile. `HOME` is
    /// not enough on Windows: Node and npm take the profile from `USERPROFILE` and the per-user
    /// directories from `APPDATA` / `LOCALAPPDATA` (spec §5.2).
    #[test]
    fn the_child_environment_points_at_the_isolated_profile() {
        let dir = tempfile::TempDir::new().expect("temporary directory");
        let (command, profile) = build(dir.path());

        for (name, sub) in [("HOME", ""), ("XDG_CONFIG_HOME", "config")] {
            let value = env_of(&command, name).unwrap_or_else(|| panic!("{name} must be set"));
            assert_eq!(
                value,
                profile.join(sub),
                "{name} must stay inside the profile"
            );
        }

        #[cfg(windows)]
        for (name, sub) in [
            ("USERPROFILE", ""),
            ("APPDATA", "AppData/Roaming"),
            ("LOCALAPPDATA", "AppData/Local"),
            ("TEMP", "tmp"),
            ("TMP", "tmp"),
        ] {
            let value = env_of(&command, name).unwrap_or_else(|| panic!("{name} must be set"));
            assert_eq!(
                value,
                profile.join(sub.replace('/', std::path::MAIN_SEPARATOR_STR)),
                "{name} must stay inside the profile"
            );
        }
    }

    /// The directories the variables point at must exist before the agent starts, or it creates
    /// them somewhere writable and the isolation stops applying.
    #[test]
    fn the_isolated_directories_are_created_before_launch() {
        let dir = tempfile::TempDir::new().expect("temporary directory");
        let (_command, profile) = build(dir.path());

        for sub in ["config", "cache", "data", "tmp"] {
            assert!(profile.join(sub).is_dir(), "`{sub}` must be prepared");
        }
        #[cfg(windows)]
        for sub in ["AppData/Roaming", "AppData/Local"] {
            assert!(
                profile
                    .join(sub.replace('/', std::path::MAIN_SEPARATOR_STR))
                    .is_dir(),
                "`{sub}` must be prepared"
            );
        }
    }

    /// A bare name must resolve through `PATH`; on Windows it must also find the `.cmd` spelling a
    /// shell would use, because `CreateProcessW` appends only `.exe` (spec §5.2).
    #[test]
    fn a_bare_command_is_resolved_through_path() {
        let resolved = resolve_executable(SHELL).expect("the shell is on PATH");
        assert!(
            resolved.is_file(),
            "`{}` must be a file",
            resolved.display()
        );
    }

    #[test]
    fn a_missing_command_does_not_resolve() {
        assert!(resolve_executable("octog-no-such-agent-binary-4c1f").is_none());
    }

    /// Review P2 (round 3): an explicit path is not taken on trust. A path that names nothing is
    /// `None` (readiness must not report it), a path that names a file is returned as given, and
    /// on Windows the `PATHEXT` spellings of an explicit path are honoured too.
    #[test]
    fn an_explicit_path_must_name_an_existing_file() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let missing = dir.path().join("missing-agent");
        assert!(resolve_executable(&missing.display().to_string()).is_none());
        assert!(resolve_executable("./missing-agent").is_none());

        let present = dir.path().join("present-agent");
        std::fs::write(&present, b"#!/bin/sh\nexit 0\n").expect("write launcher");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&present, std::fs::Permissions::from_mode(0o755))
                .expect("chmod 755");
        }
        assert_eq!(
            resolve_executable(&present.display().to_string()),
            Some(present)
        );

        #[cfg(windows)]
        {
            let cmd = dir.path().join("npx-like.cmd");
            std::fs::write(&cmd, b"@echo off\r\n").expect("write cmd");
            assert_eq!(
                resolve_executable(&dir.path().join("npx-like").display().to_string()),
                Some(cmd)
            );
        }
    }

    /// Review P2 (round 4): on Unix a file without any execute bit is not a launcher, however
    /// present it is; adding a single execute bit makes it one.
    #[cfg(unix)]
    #[test]
    fn a_file_without_an_execute_bit_does_not_resolve() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::TempDir::new().expect("tempdir");
        let launcher = dir.path().join("agent");
        std::fs::write(&launcher, b"#!/bin/sh\nexit 0\n").expect("write launcher");
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o644))
            .expect("chmod 644");
        let shown = launcher.display().to_string();
        assert!(
            resolve_executable(&shown).is_none(),
            "a 0644 file cannot be execve'd"
        );
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755))
            .expect("chmod 755");
        assert_eq!(resolve_executable(&shown), Some(launcher));
    }

    /// Review P2 (round 6): the path / bare-name decision is made on the raw spelling. A leading
    /// `.` is normalised away by `Path::components()`, so `./agent` must not be treated as the
    /// bare name `agent`.
    #[test]
    fn a_dot_slash_command_is_a_path_not_a_bare_name() {
        for path in [
            "./agent",
            ".\\agent",
            "../agent",
            "/bin/sh",
            "dir/agent",
            "C:\\x\\a",
        ] {
            assert!(names_a_path(path), "{path}");
        }
        for name in ["agent", "npx", ".hidden", "a.b", "..agent"] {
            assert!(!names_a_path(name), "{name}");
        }
        // A `./` spelling is resolved as given, never searched on PATH. Cargo runs tests with
        // the package root as cwd and that directory is not on PATH, so a launcher created there
        // proves the explicit-path branch was taken. The process cwd is not changed (it is
        // process-global and other tests in this binary depend on it).
        let exe = format!(
            "octog-launcher-probe-{}{}",
            std::process::id(),
            if cfg!(windows) { ".cmd" } else { "" }
        );
        let launcher = std::path::Path::new(&exe).to_path_buf();
        std::fs::write(&launcher, b"#!/bin/sh\nexit 0\n").expect("write launcher");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755))
                .expect("chmod 755");
        }
        let relative = format!(".{}{exe}", std::path::MAIN_SEPARATOR);
        let found = resolve_executable(&relative);
        let _ = std::fs::remove_file(&launcher);
        let found = found.expect("a ./launcher must not be looked up on PATH");
        assert_eq!(found.file_name(), launcher.file_name());
        // Post-merge review P2: the launcher is checked against the process cwd but spawned
        // with `current_dir(workdir)`, so a relative result would name a different file (or
        // nothing) at spawn time. A successful resolution is therefore always absolute.
        assert!(found.is_absolute(), "{} must be absolute", found.display());
        assert_eq!(found, std::path::absolute(&launcher).expect("absolute"));
    }

    /// npm installs `npx.cmd`, and `CreateProcessW` appends only `.exe`: without the `PATHEXT`
    /// spellings a bare `npx` would look missing on a host that has it (spec §5.2).
    #[cfg(windows)]
    #[test]
    fn a_windows_cmd_file_is_found_for_a_bare_name() {
        let dir = tempfile::TempDir::new().expect("temporary directory");
        let script = dir.path().join("npx-probe.cmd");
        std::fs::write(&script, "@echo off\r\n").expect("write probe");

        let candidates = launchable(&dir.path().join("npx-probe"), false);

        assert!(
            candidates.iter().any(|candidate| candidate == &script),
            "the .cmd spelling must be tried: {candidates:?}"
        );
    }

    /// npm installs an extensionless `npx` shell script alongside `npx.cmd`; the Windows
    /// launcher must win so readiness does not accept a file that cannot be spawned.
    #[cfg(windows)]
    #[test]
    fn windows_npx_siblings_prefer_the_cmd_launcher() {
        let dir = tempfile::TempDir::new().expect("temporary directory");
        let bare = dir.path().join("npx");
        let cmd = bare.with_extension("cmd");
        std::fs::write(&bare, b"#!/usr/bin/env bash\n").expect("write shell script");
        std::fs::write(&cmd, b"@echo off\r\n").expect("write cmd launcher");

        assert_eq!(
            resolve_executable_in("npx", dir.path().as_os_str()),
            Some(cmd)
        );
    }

    /// Post-merge review P2: a relative `PATH` entry is the same hazard as an explicit relative
    /// path — the file is found from the process cwd and would be spawned from `workdir`.
    #[test]
    fn a_relative_path_entry_resolves_to_an_absolute_file() {
        let bare = format!("octog-probe-rel-path-{}", std::process::id());
        let file_name = if cfg!(windows) {
            format!("{bare}.cmd")
        } else {
            bare.clone()
        };
        // The relative `PATH` entry names the process cwd (the package root under cargo), so
        // the probe is written there; the search path is passed in because `set_var` is `unsafe`
        // in edition 2024 and the repository forbids `unsafe`.
        let named = Path::new(&file_name).to_path_buf();
        let body = if cfg!(windows) {
            "@echo off\r\n"
        } else {
            "#!/bin/sh\nexit 0\n"
        };
        std::fs::write(&named, body).expect("write launcher");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&named, std::fs::Permissions::from_mode(0o755))
                .expect("chmod 755");
        }
        // `env::set_var` is process-global, so this test is the only one that touches `PATH`.
        let search_path = std::env::join_paths([PathBuf::from(".")]).expect("join_paths");
        let found = resolve_executable_in(&bare, &search_path);
        let found = found.expect("found through the relative PATH entry");
        assert!(found.is_absolute(), "{} must be absolute", found.display());
        assert_eq!(found, std::path::absolute(&named).expect("absolute"));
        let _ = std::fs::remove_file(&named);
    }

    /// A relative `command` must start the launcher that was checked, not a same-named file
    /// under `workdir`: the agent's working directory differs from the octog process cwd.
    #[cfg(unix)]
    #[test]
    fn a_relative_launcher_starts_from_a_different_workdir() {
        let dir = tempfile::TempDir::new().expect("temporary directory");
        let launcher = dir.path().join("agent-probe");
        std::fs::write(&launcher, b"#!/bin/sh\necho started-ok\n").expect("write launcher");
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755))
            .expect("chmod 755");
        // Put a same-named decoy in the workdir: without absolutisation the spawn would run it.
        let workdir = tempfile::TempDir::new().expect("workdir");
        std::fs::write(
            workdir.path().join("agent-probe"),
            b"#!/bin/sh\necho decoy\n",
        )
        .unwrap();
        std::fs::set_permissions(
            workdir.path().join("agent-probe"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();

        let shown = std::path::absolute(&launcher)
            .expect("absolute")
            .display()
            .to_string();
        assert!(names_a_path(&shown));
        let (mut command, _profile) = AcpEngineConfig::new(shown, dir.path())
            .build_command("acp:probe", workdir.path())
            .expect("the launcher resolves");
        let output = command.as_std_mut().output().expect("spawn");
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "started-ok");
    }

    /// Post-merge review P2: on Windows `npx` resolves to `npx.cmd`. Resolution alone is not
    /// proof that the file can be started, so this spawns a real `.cmd` through `build_command`
    /// with a cleared environment and a different `workdir`, as production does.
    #[cfg(windows)]
    #[test]
    fn a_windows_cmd_launcher_really_spawns() {
        let dir = tempfile::TempDir::new().expect("temporary directory");
        let script = dir.path().join("octog-cmd-probe.cmd");
        std::fs::write(&script, b"@echo off\r\necho cmd-ok %1\r\ncd\r\n").expect("write cmd");
        let workdir = tempfile::TempDir::new().expect("workdir");

        let resolved = resolve_executable(&script.display().to_string()).expect("resolved");
        assert!(resolved.is_absolute());
        let mut config = AcpEngineConfig::new(script.display().to_string(), dir.path());
        config.args = vec!["with space".to_string()];
        let (mut command, _profile) = config
            .build_command("acp:probe", workdir.path())
            .expect("the launcher resolves");
        let output = command.as_std_mut().output().expect("spawn .cmd");
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout)
            .replace("\r\n", "\n")
            .trim()
            .to_string();
        let mut lines = stdout.lines();
        assert_eq!(lines.next(), Some("cmd-ok \"with space\""));
        let cwd = std::path::absolute(workdir.path())
            .expect("absolute")
            .display()
            .to_string()
            .trim_end_matches('\\')
            .to_string();
        assert_eq!(lines.next(), Some(cwd.as_str()));
    }
}

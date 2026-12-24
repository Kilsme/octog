// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Harness descriptors, plugin provenance and readiness (RFC 0006 §1.4, §2.6 item 3).
//!
//! A *harness* is how one external agent CLI is started: a stable id, the transport (ACP over
//! stdio only, D0), a command line, the environment variables the child may see and a
//! capability declaration. The value types here carry no behaviour; alias resolution, plugin
//! discovery and readiness probing live in the adapters.
//!
//! Discovery, trust and enablement are three separate facts (RFC 0006 §2.6 item 3): a plugin
//! directory being readable does not mean it is trusted, and being trusted does not mean it is
//! enabled for this invocation. The audit record therefore names *why* a plugin was loaded.

/// The only transport a harness may use (RFC 0006 D0).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessTransport {
    /// Agent Client Protocol over the child's stdin/stdout.
    AcpStdio,
}

impl HarnessTransport {
    /// Wire name used in manifests.
    pub const ACP_STDIO: &'static str = "acp-stdio";
}

/// How a harness treats the `systemPrompt` capability (RFC 0006 §1.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemPromptMode {
    /// The harness replaces its own prompt with the supplied one.
    Override,
    /// The harness appends the supplied prompt to its own.
    Append,
}

impl SystemPromptMode {
    /// Parses the manifest wire name; anything else is rejected by the caller.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "override" => Some(Self::Override),
            "append" => Some(Self::Append),
            _ => None,
        }
    }
}

/// Capabilities one harness declares (RFC 0006 §1.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HarnessCapabilities {
    /// Whether and how `systemPrompt` is honoured.
    pub system_prompt: Option<SystemPromptMode>,
    /// Whether MCP servers can be injected into the session.
    pub mcp_injection: bool,
}

/// How to start one harness (RFC 0006 §1.4 `HarnessDescriptor`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessDescriptor {
    /// Stable harness id in the `<kind>:<name>` form used by the engine registry.
    pub id: String,
    /// Names that resolve to this descriptor.
    pub aliases: Vec<String>,
    /// Transport; only [`HarnessTransport::AcpStdio`] exists.
    pub transport: HarnessTransport,
    /// Executable to launch.
    pub command: String,
    /// Arguments for that executable.
    pub args: Vec<String>,
    /// Host environment variables copied into the child, by name.
    ///
    /// A name here only makes the variable *eligible*: operator policy still decides, and the
    /// child environment is always cleared first (RFC 0006 §2.6 item 3).
    pub env_allowlist: Vec<String>,
    /// Declared capabilities.
    pub capabilities: HarnessCapabilities,
    /// Model vendor this harness runs on (RFC 0006 D7: cross-vendor review uses the model
    /// vendor). Declared by the engine registry: built-in presets carry it, a plugin manifest
    /// may declare it; `None` means the harness does not say.
    pub vendor: Option<String>,
}

/// Why a harness plugin was enabled (RFC 0006 §2.6 item 3, priority highest first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PluginEnablement {
    /// `--enable-workspace-plugin <path>`: a path named for this invocation only.
    CliArgument,
    /// `[agent_defaults] workspace_plugin_paths` in the operator settings file.
    AllowlistKey,
    /// A plugin in the user-level directory, enabled by default.
    UserLevelDefault,
}

impl PluginEnablement {
    /// Audit wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CliArgument => "cli-argument",
            Self::AllowlistKey => "allowlist-key",
            Self::UserLevelDefault => "user-level-default",
        }
    }
}

/// Where a plugin was found and under which authority it is considered for loading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessPluginSource {
    /// Path exactly as configured or discovered, never resolved (RFC 0006 §2.6 item 3 audit).
    pub source_path: String,
    /// Why this source is enabled.
    pub enabled_by: PluginEnablement,
}

/// Outcome of loading one plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginLoadResult {
    /// The manifest validated and the descriptor was accepted.
    Loaded,
    /// The manifest was rejected; the plugin is skipped and others are unaffected.
    Quarantined,
}

impl PluginLoadResult {
    /// Audit wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Loaded => "loaded",
            Self::Quarantined => "quarantined",
        }
    }
}

/// One plugin load audit row (RFC 0006 §2.6 item 3).
///
/// `reason` is sanitized: it names the manifest field and the rule, never file contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginLoadAudit {
    /// Path as configured, not resolved.
    pub source_path: String,
    /// Harness id declared by the manifest, or `<unknown>` when it could not be read.
    pub harness_id: String,
    /// Why this source was enabled.
    pub enabled_by: PluginEnablement,
    /// `loaded` or `quarantined`.
    pub result: PluginLoadResult,
    /// Sanitized reason; `ok` for a loaded plugin.
    pub reason: String,
}

/// Why a harness is not ready (RFC 0006 §1.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadinessReason {
    /// The launcher is not on `PATH`.
    BinaryMissing,
    /// The binary exists but the harness reports that it is not authenticated.
    NeedsAuth,
    /// The binary exists but is older than the version the harness requires.
    VersionTooLow,
    /// Mandatory permission mode was rejected or not acknowledged.
    ModeUnsupported,
    /// The bridge could not be started with isolated settings.
    IsolationUnsupported,
    /// Required behavioral evidence is missing or failed.
    AttestationFailed,
}

impl ReadinessReason {
    /// Wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BinaryMissing => "binary-missing",
            Self::NeedsAuth => "needs-auth",
            Self::VersionTooLow => "version-too-low",
            Self::ModeUnsupported => "mode-unsupported",
            Self::IsolationUnsupported => "isolation-unsupported",
            Self::AttestationFailed => "attestation-failed",
        }
    }
}

/// Readiness of one harness key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadinessStatus {
    /// The harness can be selected.
    Ready,
    /// Not selectable, with a machine-readable category.
    NotReady(ReadinessReason),
}

impl serde::Serialize for ReadinessStatus {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Ready => serializer.serialize_bool(true),
            Self::NotReady(reason) => serializer.serialize_str(reason.as_str()),
        }
    }
}

impl ReadinessStatus {
    /// Wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::NotReady(reason) => reason.as_str(),
        }
    }
}

/// One row of the readiness report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessReadiness {
    /// One of the seven agreed harness keys (RFC 0006 §1.4).
    pub key: String,
    /// Status of that harness.
    pub status: ReadinessStatus,
    /// Descriptor id the key resolved to, when it did.
    pub harness_id: Option<String>,
}

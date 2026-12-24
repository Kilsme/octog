// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Launch presets for the ACP agents this phase supports.
//!
//! A preset is only a command line: it carries no credential handling and no configuration of its
//! own. Authentication stays where it belongs — inside the agent, against the profile directory the
//! engine isolates for it (spec §5 items 2-4). That is also why every preset goes through `npx`:
//! no global install is required on the host, and the version in the profile is explicit.
//!
//! Every package is pinned to an exact version. `npx -y <name>` resolves the `latest` tag at run
//! time, so the same `octog` binary would speak whatever ACP dialect the bridge shipped that day —
//! a protocol change would arrive as a mysterious runtime failure instead of a diff. The pins below
//! were verified against `agent-client-protocol` 5.9.0 in `Cargo.toml`; raising one is a review
//! item, not a routine refresh.

use std::path::Path;
use std::sync::Arc;

use crate::contracts::errors::AgentError;
use crate::contracts::ports::PermissionHandler;

use super::AcpEngine;
use super::config::AcpEngineConfig;

/// How to start one well-known ACP agent.
#[derive(Debug, Clone, Copy)]
pub struct AcpPreset {
    /// Engine id, in the `<kind>:<name>` form from RFC 0012 §3.1.
    pub engine_id: &'static str,
    /// Executable to launch.
    pub command: &'static str,
    /// Arguments for that executable.
    pub args: &'static [&'static str],
    /// Model vendor the harness serves (RFC 0006 D7).
    pub vendor: &'static str,
}

impl AcpPreset {
    /// Builds the engine for this preset.
    ///
    /// `data_dir` roots the per-agent profile, so two agents never share a `HOME` and therefore
    /// never share credentials or session state.
    pub fn engine(
        &self,
        data_dir: &Path,
        permission: Arc<dyn PermissionHandler>,
    ) -> Result<AcpEngine, AgentError> {
        let config = AcpEngineConfig::new(self.command, data_dir)
            .args(self.args.iter().copied())
            .vendor(Some(self.vendor.to_string()));
        AcpEngine::new(self.engine_id, config, permission)
    }
}

/// Claude Code through the official ACP bridge.
///
/// The bridge was published as `@zed-industries/claude-code-acp` and renamed to
/// `@agentclientprotocol/claude-agent-acp`; the old name still resolves but is deprecated, so the
/// preset follows the new one.
pub const CLAUDE_CODE: AcpPreset = AcpPreset {
    engine_id: "acp:claude-code",
    command: "npx",
    args: &["-y", "@agentclientprotocol/claude-agent-acp@0.117.1"],
    vendor: "anthropic",
};

/// Codex CLI through its ACP bridge.
pub const CODEX: AcpPreset = AcpPreset {
    engine_id: "acp:codex",
    command: "npx",
    args: &["-y", "@agentclientprotocol/codex-acp@2.14.1"],
    vendor: "openai",
};

/// Every preset this phase offers, in registration order.
pub const PRESETS: &[AcpPreset] = &[CLAUDE_CODE, CODEX];

#[cfg(test)]
mod tests {
    use super::*;

    /// The version is what makes the protocol surface stable. `npx -y <name>` would resolve
    /// `latest` on every launch, so an unpinned entry is a runtime dependency on someone else's
    /// release schedule.
    #[test]
    fn every_bridge_is_pinned_to_an_exact_version() {
        for preset in PRESETS {
            let spec = preset
                .args
                .last()
                .unwrap_or_else(|| panic!("{} has no package argument", preset.engine_id));
            let (package, version) = spec
                .rsplit_once('@')
                .unwrap_or_else(|| panic!("{} is not pinned: {spec}", preset.engine_id));
            assert!(
                !package.is_empty(),
                "{} names no package: {spec}",
                preset.engine_id
            );
            assert!(
                version.split('.').count() == 3
                    && version
                        .split('.')
                        .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit())),
                "{} must name an exact x.y.z version, got `{version}`",
                preset.engine_id
            );
        }
    }

    /// Two presets under one id would make the registry reject the second at startup; the earlier
    /// mistake is cheaper to catch here.
    #[test]
    fn preset_ids_are_unique_and_well_formed() {
        for (index, preset) in PRESETS.iter().enumerate() {
            assert!(
                preset.engine_id.starts_with("acp:") && preset.engine_id.len() > 4,
                "{} is not an `acp:<name>` id",
                preset.engine_id
            );
            assert!(
                PRESETS[..index]
                    .iter()
                    .all(|earlier| earlier.engine_id != preset.engine_id),
                "{} is registered twice",
                preset.engine_id
            );
        }
    }
}

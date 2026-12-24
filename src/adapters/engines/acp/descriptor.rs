// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Built-in harness descriptors and the RFC 0006 §1.4 compatibility aliases (P23-B B-05).
//!
//! An alias is resolved against built-in descriptors first and then against plugin descriptors
//! the caller has already loaded. Resolution never spawns anything and never trusts a plugin
//! that was not enabled: the caller decides what goes into `plugins`.

use crate::contracts::harness::{
    HarnessCapabilities, HarnessDescriptor, HarnessReadiness, HarnessTransport, ReadinessReason,
    ReadinessStatus, SystemPromptMode,
};

use super::config::resolve_executable;
use super::preset::{AcpPreset, CLAUDE_CODE, CODEX};

/// Why an alias did not resolve (RFC 0006 §1.4: the five conditional harnesses).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnresolvedReason {
    /// The alias is on the RFC list but has no upstream ACP bridge yet; a plugin may supply it.
    NoUpstreamBridge,
    /// The name is not one of the compatibility aliases nor a known descriptor id.
    UnknownName,
}

impl UnresolvedReason {
    /// Stable, path-free reason text.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NoUpstreamBridge => "no upstream ACP bridge; a harness plugin may supply it",
            Self::UnknownName => "not a known harness id or alias",
        }
    }
}

/// Result of resolving a harness name from `executor.config.harness`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// The name resolved to a descriptor.
    Resolved(HarnessDescriptor),
    /// The name is unknown, with the reason.
    Unresolved(UnresolvedReason),
}

/// The eight compatibility aliases of RFC 0006 §1.4.
pub const ALIASES: &[&str] = &[
    "claude-native",
    "codex-native",
    "claude-sdk",
    "opencode-native",
    "cursor-native",
    "hermes-native",
    "antigravity-native",
    "pi",
];

/// The seven readiness keys of RFC 0006 §1.4 (the brain's `claude-sdk` is not among them).
pub const READINESS_KEYS: &[&str] = &[
    "claude-native",
    "codex-native",
    "opencode-native",
    "cursor-native",
    "hermes-native",
    "antigravity-native",
    "pi",
];

/// Aliases that map to a built-in harness; the remaining ones are conditional.
const BUILTIN_ALIASES: &[(&str, &str)] = &[
    ("claude-native", "acp:claude-code"),
    ("claude-sdk", "acp:claude-code"),
    ("codex-native", "acp:codex"),
];

/// Built-in descriptors, derived from the pinned presets.
///
/// Capabilities follow RFC 0006 §2.6 item 4: claude replaces the system prompt, codex appends.
pub fn builtins() -> Vec<HarnessDescriptor> {
    vec![
        preset_descriptor(&CLAUDE_CODE, SystemPromptMode::Override),
        preset_descriptor(&CODEX, SystemPromptMode::Append),
    ]
}

/// Every alias a descriptor answers to: its id, its declared aliases and the built-in table.
pub fn names_of(descriptor: &HarnessDescriptor) -> Vec<&str> {
    let mut names = vec![descriptor.id.as_str()];
    names.extend(descriptor.aliases.iter().map(String::as_str));
    names.extend(
        BUILTIN_ALIASES
            .iter()
            .filter(|(_, id)| *id == descriptor.id)
            .map(|(alias, _)| *alias),
    );
    names
}

/// Resolves `name`: an exact descriptor id wins over any alias, built-ins win over plugins, and
/// aliases are consulted only when no id matches.
pub fn resolve(name: &str, plugins: &[HarnessDescriptor]) -> Resolution {
    let builtins = builtins();
    let all = || builtins.iter().chain(plugins.iter());
    if let Some(found) = all().find(|descriptor| descriptor.id == name) {
        return Resolution::Resolved(found.clone());
    }
    if let Some(found) = all().find(|descriptor| names_of(descriptor).contains(&name)) {
        return Resolution::Resolved(found.clone());
    }
    if ALIASES.contains(&name) {
        return Resolution::Unresolved(UnresolvedReason::NoUpstreamBridge);
    }
    Resolution::Unresolved(UnresolvedReason::UnknownName)
}

fn preset_descriptor(preset: &AcpPreset, system_prompt: SystemPromptMode) -> HarnessDescriptor {
    let (id, command, args) = (preset.engine_id, preset.command, preset.args);
    HarnessDescriptor {
        id: id.to_string(),
        aliases: BUILTIN_ALIASES
            .iter()
            .filter(|(_, target)| *target == id)
            .map(|(alias, _)| (*alias).to_string())
            .collect(),
        transport: HarnessTransport::AcpStdio,
        command: command.to_string(),
        args: args.iter().map(|arg| (*arg).to_string()).collect(),
        env_allowlist: Vec::new(),
        capabilities: HarnessCapabilities {
            system_prompt: Some(system_prompt),
            mcp_injection: true,
        },
        vendor: Some(preset.vendor.to_string()),
    }
}

/// Probes every readiness key without starting a process (RFC 0006 §1.4, P23-B B-07).
///
/// Only the launcher's presence is observable without running it, so this pass reports
/// `binary-missing` for a launcher that cannot be resolved and `ready` otherwise; it never
/// claims `needs-auth` or `version-too-low`, which require running the harness (P23-D). A key
/// that resolves to no descriptor at all is `binary-missing` with no harness id.
pub fn readiness(plugins: &[HarnessDescriptor]) -> Vec<HarnessReadiness> {
    readiness_with(plugins, |command| resolve_executable(command).is_some())
}

/// [`readiness`] with the launcher lookup injected, so tests do not depend on the host `PATH`.
pub fn readiness_with(
    plugins: &[HarnessDescriptor],
    launcher_present: impl Fn(&str) -> bool,
) -> Vec<HarnessReadiness> {
    READINESS_KEYS
        .iter()
        .map(|key| match resolve(key, plugins) {
            Resolution::Resolved(descriptor) => HarnessReadiness {
                key: (*key).to_string(),
                harness_id: Some(descriptor.id.clone()),
                status: if launcher_present(&descriptor.command) {
                    ReadinessStatus::Ready
                } else {
                    ReadinessStatus::NotReady(ReadinessReason::BinaryMissing)
                },
            },
            Resolution::Unresolved(_) => HarnessReadiness {
                key: (*key).to_string(),
                harness_id: None,
                status: ReadinessStatus::NotReady(ReadinessReason::BinaryMissing),
            },
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// B-05: the three fixed mappings of RFC 0006 §1.4.
    #[test]
    fn fixed_aliases_resolve_to_their_builtin_descriptors() {
        for (alias, id) in BUILTIN_ALIASES {
            match resolve(alias, &[]) {
                Resolution::Resolved(descriptor) => assert_eq!(descriptor.id, *id, "{alias}"),
                other => panic!("{alias} did not resolve: {other:?}"),
            }
        }
    }

    /// B-05: the five conditional names are recognised but unresolved without a plugin.
    #[test]
    fn conditional_aliases_are_unresolved_with_a_reason() {
        for alias in [
            "opencode-native",
            "cursor-native",
            "hermes-native",
            "antigravity-native",
            "pi",
        ] {
            assert_eq!(
                resolve(alias, &[]),
                Resolution::Unresolved(UnresolvedReason::NoUpstreamBridge),
                "{alias}"
            );
        }
    }

    /// An unknown name is a different failure from a known-but-conditional one.
    #[test]
    fn unknown_names_are_unresolved_as_unknown() {
        assert_eq!(
            resolve("cursor", &[]),
            Resolution::Unresolved(UnresolvedReason::UnknownName)
        );
    }

    /// A descriptor id is itself a valid name.
    #[test]
    fn descriptor_ids_resolve_directly() {
        assert!(matches!(
            resolve("acp:codex", &[]),
            Resolution::Resolved(d) if d.id == "acp:codex"
        ));
    }

    /// Review P2: an exact id wins over another plugin's alias of the same spelling, whatever
    /// the list order.
    #[test]
    fn exact_id_wins_over_an_alias() {
        let mut a = builtins().remove(0);
        a.id = "acp:a".to_string();
        a.aliases = vec!["acp:z".to_string()];
        let mut z = a.clone();
        z.id = "acp:z".to_string();
        z.aliases = Vec::new();
        for plugins in [vec![a.clone(), z.clone()], vec![z.clone(), a.clone()]] {
            match resolve("acp:z", &plugins) {
                Resolution::Resolved(d) => assert_eq!(d.id, "acp:z"),
                other => panic!("{other:?}"),
            }
        }
    }

    /// RFC 0006 §1.4: the seven readiness keys exclude the brain's `claude-sdk`.
    #[test]
    fn readiness_keys_are_the_seven_worker_names() {
        assert_eq!(READINESS_KEYS.len(), 7);
        assert!(!READINESS_KEYS.contains(&"claude-sdk"));
        assert_eq!(ALIASES.len(), 8);
    }

    /// Capabilities are declared per engine, not assumed common (RFC 0006 §1.4).
    #[test]
    fn builtin_capabilities_are_declared_per_engine() {
        let builtins = builtins();
        let claude = builtins.iter().find(|d| d.id == "acp:claude-code").unwrap();
        let codex = builtins.iter().find(|d| d.id == "acp:codex").unwrap();
        assert_eq!(
            claude.capabilities.system_prompt,
            Some(SystemPromptMode::Override)
        );
        assert_eq!(
            codex.capabilities.system_prompt,
            Some(SystemPromptMode::Append)
        );
        assert!(claude.capabilities.mcp_injection && codex.capabilities.mcp_injection);
    }

    /// B-07: seven keys, none installed -> every row `binary-missing` with a reason name.
    #[test]
    fn readiness_with_nothing_installed_reports_seven_binary_missing_rows() {
        let rows = readiness_with(&[], |_| false);
        assert_eq!(rows.len(), 7);
        for row in &rows {
            assert!(READINESS_KEYS.contains(&row.key.as_str()));
            match row.status {
                ReadinessStatus::NotReady(ReadinessReason::BinaryMissing) => {}
                other => panic!("{}: {other:?}", row.key),
            }
            assert_eq!(row.status.as_str(), "binary-missing");
        }
        // claude-native / codex-native resolve to a descriptor even when the binary is absent;
        // the five conditional keys have no descriptor without a plugin.
        assert_eq!(
            rows.iter()
                .find(|r| r.key == "claude-native")
                .unwrap()
                .harness_id,
            Some("acp:claude-code".to_string())
        );
        assert_eq!(
            rows.iter().find(|r| r.key == "pi").unwrap().harness_id,
            None
        );
    }

    /// A present launcher flips the row to `ready` without any process being started.
    #[test]
    fn readiness_marks_a_resolved_launcher_ready() {
        let rows = readiness_with(&[], |command| command == "npx");
        assert_eq!(
            rows.iter()
                .find(|r| r.key == "codex-native")
                .unwrap()
                .status,
            ReadinessStatus::Ready
        );
    }

    /// Review P2 (round 3): readiness uses the real resolver, so a plugin whose launcher is an
    /// explicit path that does not exist is `binary-missing`, and one that exists is `ready`.
    #[test]
    fn readiness_does_not_trust_an_explicit_launcher_path() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let present = dir.path().join("present-agent");
        std::fs::write(&present, b"#!/bin/sh\nexit 0\n").expect("write launcher");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&present, std::fs::Permissions::from_mode(0o755))
                .expect("chmod 755");
        }
        let missing = dir.path().join("missing-agent");
        let descriptor = |command: String| HarnessDescriptor {
            id: "acp:pi".to_string(),
            aliases: vec!["pi".to_string()],
            transport: HarnessTransport::AcpStdio,
            command,
            args: Vec::new(),
            env_allowlist: Vec::new(),
            capabilities: HarnessCapabilities {
                system_prompt: None,
                mcp_injection: false,
            },
            vendor: None,
        };
        let status = |plugins: &[HarnessDescriptor]| {
            readiness(plugins)
                .into_iter()
                .find(|row| row.key == "pi")
                .expect("pi row")
                .status
        };
        assert_eq!(
            status(&[descriptor(missing.display().to_string())]),
            ReadinessStatus::NotReady(ReadinessReason::BinaryMissing)
        );
        assert_eq!(
            status(&[descriptor(present.display().to_string())]),
            ReadinessStatus::Ready
        );
    }

    /// Review P2 (round 4): readiness follows the resolver, so a launcher that exists but has no
    /// execute bit is `binary-missing`, and becomes `ready` once the bit is set.
    #[cfg(unix)]
    #[test]
    fn readiness_rejects_a_launcher_without_execute_permission() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::TempDir::new().expect("tempdir");
        let launcher = dir.path().join("agent");
        std::fs::write(&launcher, b"#!/bin/sh\nexit 0\n").expect("write launcher");
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o644))
            .expect("chmod 644");
        let plugin = HarnessDescriptor {
            id: "acp:pi".to_string(),
            aliases: vec!["pi".to_string()],
            transport: HarnessTransport::AcpStdio,
            command: launcher.display().to_string(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            capabilities: HarnessCapabilities {
                system_prompt: None,
                mcp_injection: false,
            },
            vendor: None,
        };
        let status = |plugins: &[HarnessDescriptor]| {
            readiness(plugins)
                .into_iter()
                .find(|row| row.key == "pi")
                .expect("pi row")
                .status
        };
        assert_eq!(
            status(std::slice::from_ref(&plugin)),
            ReadinessStatus::NotReady(ReadinessReason::BinaryMissing)
        );
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755))
            .expect("chmod 755");
        assert_eq!(status(&[plugin]), ReadinessStatus::Ready);
    }
}

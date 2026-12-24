// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Harness plugin discovery, trust and enablement (RFC 0006 §2.6 item 3, P23-B B-06).
//!
//! A plugin is a directory holding a `plugin.yaml` manifest. The manifest is *data*: it becomes an
//! [`HarnessDescriptor`] for the ACP launcher and nothing else (D0). No launcher is started here,
//! no plugin code runs, and a plugin may not declare an MCP transport (that is a separate boundary,
//! RFC 0006 §1.4).
//!
//! Three facts are kept apart on purpose:
//!
//! - **discovery**: which plugin directories exist;
//! - **trust**: whether a workspace `.octog/plugins/` entry was enabled for this invocation, by
//!   the CLI argument or the operator allowlist key;
//! - **enablement**: which source wins when the same harness id appears twice. Priority is
//!   CLI argument > allowlist key > user-level default. A higher-priority source only decides
//!   *which manifest is parsed*; the winner still goes through manifest validation, and execution
//!   later goes through `env_clear` and the environment allowlist like any other plugin.
//!
//! Every parsed manifest produces exactly one audit row with the path as configured (never
//! resolved). A workspace plugin that is not enabled is not even read: it appears neither in the
//! descriptor list nor in the audit.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::contracts::agent_spec::{AgentSpecError, DocumentNode};
use crate::contracts::harness::{
    HarnessCapabilities, HarnessDescriptor, HarnessPluginSource, HarnessTransport,
    PluginEnablement, PluginLoadAudit, PluginLoadResult, SystemPromptMode,
};

/// Workspace-level plugin directory relative to the agent directory (RFC 0006 §3.3).
pub const WORKSPACE_PLUGIN_DIR: &str = ".octog/plugins";
/// File name of a plugin manifest inside a plugin directory.
pub const MANIFEST_FILE: &str = "plugin.yaml";

/// Which plugin sources to consider.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginDiscovery {
    /// User-level directory (`$OCTOG_HOME/plugins`, default `~/.octog/plugins`); enabled by default.
    pub user_level_dir: Option<PathBuf>,
    /// Paths enabled by `--enable-workspace-plugin <path>` for this invocation.
    pub cli_enabled: Vec<PathBuf>,
    /// Paths enabled by `[agent_defaults] workspace_plugin_paths`.
    pub allowlisted: Vec<PathBuf>,
}

/// Result of a discovery pass: loadable descriptors plus one audit row per parsed manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginLoad {
    /// Descriptors keyed by harness id; losers of an id collision are absent.
    pub descriptors: BTreeMap<String, HarnessDescriptor>,
    /// One row per parsed manifest, in source-priority order.
    pub audit: Vec<PluginLoadAudit>,
}

impl PluginLoad {
    /// Loaded descriptors sorted by id.
    pub fn list(&self) -> Vec<HarnessDescriptor> {
        self.descriptors.values().cloned().collect()
    }
}

/// Runs discovery over `discovery`.
///
/// Reads plugin manifests only; never executes a launcher and never writes.
pub fn load(discovery: &PluginDiscovery) -> PluginLoad {
    let mut sources: Vec<HarnessPluginSource> = Vec::new();
    // Paths named by (1) or (2) are explicit sources whatever directory they live in, so CLI
    // paths go first, then allowlist paths that are not already covered (the same path enabled
    // by both is one source, audited as the higher-priority one; B-06 e covers two *different*
    // paths with the same harness id).
    // Each list is de-duplicated in order, so a path named twice under one source is parsed once
    // instead of being audited as a conflict with itself.
    let mut explicit: Vec<PathBuf> = Vec::new();
    for (paths, enabled_by) in [
        (&discovery.cli_enabled, PluginEnablement::CliArgument),
        (&discovery.allowlisted, PluginEnablement::AllowlistKey),
    ] {
        for path in paths {
            if !explicit.contains(path) {
                sources.push(source(path, enabled_by));
                explicit.push(path.clone());
            }
        }
    }
    if let Some(dir) = &discovery.user_level_dir {
        for path in subdirectories(dir) {
            if explicit.contains(&path) {
                continue;
            }
            sources.push(source(&path, PluginEnablement::UserLevelDefault));
        }
    }
    // `workspace_dir` is deliberately not scanned: a workspace plugin is read only through the
    // path (1) or (2) names, so an unenabled `.octog/plugins/<x>` is never even parsed (B-06 c1).

    let mut load = PluginLoad::default();
    let builtin_names: Vec<String> = super::descriptor::builtins()
        .iter()
        .flat_map(super::descriptor::names_of)
        .map(str::to_string)
        .collect();
    // Every name a descriptor answers to (id, aliases and the built-in aliases of that id) maps
    // to the highest-priority source that claimed it, **whether or not that manifest validated**.
    // A rejected high-priority manifest still reserves its id: falling back to a lower-priority
    // plugin of the same id would silently run an implementation the operator did not choose.
    // The loser is quarantined with a reason that names the claimant's path and says whether
    // that claimant loaded or was itself rejected.
    #[derive(Clone)]
    struct Claim {
        enabled_by: PluginEnablement,
        loaded: bool,
        source_path: String,
    }
    let mut owner: BTreeMap<String, Claim> = BTreeMap::new();
    let claim = |source: &HarnessPluginSource, loaded: bool| Claim {
        enabled_by: source.enabled_by,
        loaded,
        source_path: source.source_path.clone(),
    };
    for source in sources {
        let source_path = source.source_path.clone();
        let claimed = claimed_names(&source_path);
        let harness_id = claimed
            .first()
            .cloned()
            .unwrap_or_else(|| "<unreadable>".to_string());
        match parse_manifest(&source_path) {
            Ok(descriptor) => {
                let names = super::descriptor::names_of(&descriptor);
                if let Some(name) = names
                    .iter()
                    .find(|name| builtin_names.iter().any(|builtin| builtin == *name))
                {
                    for claimed in &names {
                        owner
                            .entry((*claimed).to_string())
                            .or_insert_with(|| claim(&source, false));
                    }
                    load.audit.push(PluginLoadAudit {
                        source_path,
                        harness_id: descriptor.id.clone(),
                        enabled_by: source.enabled_by,
                        result: PluginLoadResult::Quarantined,
                        reason: format!("name `{name}` is owned by a built-in harness"),
                    });
                    continue;
                }
                let collision = names
                    .iter()
                    .find_map(|name| owner.get(*name).map(|claim| (*name, claim.clone())));
                if let Some((name, holder)) = collision {
                    // Every other name this manifest declared stays reserved too, exactly as in
                    // the built-in and rejected branches above: the colliding name is not the
                    // only thing an operator-chosen source claimed.
                    for claimed in names.iter().filter(|claimed| **claimed != name) {
                        owner
                            .entry((*claimed).to_string())
                            .or_insert_with(|| claim(&source, false));
                    }
                    let verdict = if holder.loaded {
                        format!("name `{name}` already loaded from `{}`", holder.source_path)
                    } else {
                        format!(
                            "name `{name}` is claimed by `{}`, which was rejected; not falling back to a lower-priority source",
                            holder.source_path
                        )
                    };
                    load.audit.push(PluginLoadAudit {
                        source_path,
                        harness_id: descriptor.id.clone(),
                        enabled_by: source.enabled_by,
                        result: PluginLoadResult::Quarantined,
                        reason: format!("{verdict} ({})", holder.enabled_by.as_str()),
                    });
                    continue;
                }
                for name in &names {
                    owner.insert((*name).to_string(), claim(&source, true));
                }
                load.audit.push(PluginLoadAudit {
                    source_path,
                    harness_id: descriptor.id.clone(),
                    enabled_by: source.enabled_by,
                    result: PluginLoadResult::Loaded,
                    reason: "ok".to_string(),
                });
                load.descriptors.insert(descriptor.id.clone(), descriptor);
            }
            Err(reason) => {
                // Reserve every well-formed name a rejected manifest still managed to declare
                // (its id and its aliases), so no lower-priority source takes any of them over.
                // A manifest whose id cannot be read claims nothing and therefore cannot affect
                // unrelated plugins.
                for name in &claimed {
                    owner
                        .entry(name.clone())
                        .or_insert_with(|| claim(&source, false));
                }
                load.audit.push(PluginLoadAudit {
                    source_path,
                    harness_id,
                    enabled_by: source.enabled_by,
                    result: PluginLoadResult::Quarantined,
                    reason,
                });
            }
        }
    }
    // `PluginEnablement` is declared highest priority first, so the stable ascending sort
    // already yields source-priority order (CLI argument, allowlist key, user-level default);
    // rows of equal priority keep their processing order.
    load.audit.sort_by_key(|row| row.enabled_by);
    load
}

fn source(path: &Path, enabled_by: PluginEnablement) -> HarnessPluginSource {
    HarnessPluginSource {
        source_path: path.display().to_string(),
        enabled_by,
    }
}

/// Immediate sub-directories of `dir`, sorted; an unreadable directory yields none.
fn subdirectories(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    paths.sort();
    paths
}

/// The names a manifest claims, read loosely: its `id` first, then every well-formed alias
/// (a non-empty string). Used for audit rows and to reserve names on rejection; nothing here
/// decides whether the manifest is accepted. A manifest without a readable `id` claims nothing:
/// an identity-less manifest must not be able to reserve aliases and quarantine unrelated
/// plugins.
///
/// A manifest the strict YAML parser rejects (a duplicate key, for instance) declares its `id`
/// no less: that id is still reserved, through [`unambiguous_id`], which reads only a single
/// top-level `id` that every such line agrees on.
fn claimed_names(plugin_dir: &str) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(Path::new(plugin_dir).join(MANIFEST_FILE)) else {
        return Vec::new();
    };
    let document = match crate::adapters::agent_spec::parse_str(&text, plugin_dir) {
        Ok(document) => document,
        // The document does not parse, so aliases cannot be read reliably (they may be the very
        // duplicate key). Only the id is reserved, and only when it is unambiguous.
        Err(_) => return unambiguous_id(&text).into_iter().collect(),
    };
    let Some(DocumentNode::Scalar(id)) = document.get("id") else {
        return Vec::new();
    };
    if id.trim().is_empty() {
        return Vec::new();
    }
    let mut names = vec![id.clone()];
    if let Some(DocumentNode::Sequence(aliases)) = document.get("aliases") {
        for alias in aliases {
            if let DocumentNode::Scalar(alias) = alias
                && !alias.trim().is_empty()
                && !names.contains(alias)
            {
                names.push(alias.clone());
            }
        }
    }
    names
}

/// The single top-level `id` a manifest that failed to parse declares, if every top-level `id`
/// line names the same non-empty value; otherwise `None`.
///
/// Restricted to a line-level `id: <value>` at column zero with a plain or single-quoted value,
/// so a nested or block-style document never yields a guessed identity. A duplicate key is
/// exactly the case this serves: a repeated `command` must not let a lower-priority plugin take
/// the id over. Two different ids are ambiguous and reserve nothing.
fn unambiguous_id(text: &str) -> Option<String> {
    let mut claimed: Option<String> = None;
    for line in text.lines() {
        let Some(value) = line.strip_prefix("id:") else {
            continue;
        };
        let value = value.trim();
        let value = match value
            .strip_prefix('\'')
            .and_then(|rest| rest.strip_suffix('\''))
        {
            Some(quoted) => quoted,
            None => value.split('#').next().unwrap_or("").trim(),
        };
        if value.is_empty() || value.contains(char::is_whitespace) {
            return None;
        }
        match &claimed {
            Some(previous) if previous != value => return None,
            Some(_) => {}
            None => claimed = Some(value.to_string()),
        }
    }
    claimed
}

/// Parses and validates one `plugin.yaml` into a descriptor.
///
/// Returns a sanitized reason on rejection. Rejections are fail-closed: unknown keys, a transport
/// other than `acp-stdio`, any MCP declaration, an id outside `<kind>:<name>`, an empty command,
/// or an unknown capability mode.
pub fn parse_manifest(plugin_dir: &str) -> Result<HarnessDescriptor, String> {
    let path = Path::new(plugin_dir).join(MANIFEST_FILE);
    let text = std::fs::read_to_string(&path).map_err(|_| "manifest cannot be read".to_string())?;
    let document = parse_manifest_str(&text, plugin_dir).map_err(|error| error.to_string())?;
    descriptor_from(&document)
}

/// [`parse_manifest`] over already-read text; the fail-closed YAML rules are the agent-spec ones.
pub fn parse_manifest_str(text: &str, display_root: &str) -> Result<DocumentNode, AgentSpecError> {
    crate::adapters::agent_spec::parse_str(text, display_root)
}

fn descriptor_from(document: &DocumentNode) -> Result<HarnessDescriptor, String> {
    use DocumentNode as N;
    let N::Mapping(entries) = document else {
        return Err("manifest must be a mapping".to_string());
    };
    for (key, _) in entries {
        // A plugin is an ACP launcher only (D0); declaring servers or tools is a different
        // boundary and must not ride in through a manifest. These are named explicitly so the
        // audit reason says what was refused, not merely "unknown field".
        if matches!(key.as_str(), "mcp" | "servers" | "tools" | "transport_args") {
            return Err(format!(
                "field `{key}` is not allowed in a harness plugin manifest (an ACP launcher only)"
            ));
        }
        if !matches!(
            key.as_str(),
            "id" | "transport" | "command" | "args" | "env" | "capabilities" | "aliases" | "vendor"
        ) {
            return Err(format!("unknown field `{key}`"));
        }
    }

    let id = required_scalar(document, "id")?;
    let well_formed = id
        .strip_prefix("acp:")
        .is_some_and(|name| !name.is_empty() && !name.contains(char::is_whitespace));
    if !well_formed {
        return Err("id must be an `acp:<name>` harness id".to_string());
    }
    let transport = required_scalar(document, "transport")?;
    if transport != HarnessTransport::ACP_STDIO {
        return Err(format!(
            "transport must be `{}`, plugins cannot declare another transport",
            HarnessTransport::ACP_STDIO
        ));
    }
    let command = required_scalar(document, "command")?;
    if command.trim().is_empty() {
        return Err("command must not be empty".to_string());
    }
    let args = match document.get("args") {
        None => Vec::new(),
        Some(N::Sequence(items)) => items
            .iter()
            .map(|item| match item {
                N::Scalar(text) => Ok(text.clone()),
                _ => Err("args must be a list of strings".to_string()),
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err("args must be a list of strings".to_string()),
    };
    let env_allowlist = non_empty_string_list(document, "env")?;
    let aliases = non_empty_string_list(document, "aliases")?;
    // The model vendor (RFC 0006 D7). Optional, but a declared one must be a non-blank scalar:
    // cross-vendor review compares it, so an empty value would read as "different vendor".
    let vendor = match document.get("vendor") {
        None => None,
        Some(N::Scalar(vendor)) if !vendor.trim().is_empty() => Some(vendor.trim().to_string()),
        Some(N::Scalar(_)) => return Err("vendor must not be empty".to_string()),
        Some(_) => return Err("vendor must be a string".to_string()),
    };
    // An alias that repeats the id adds a second spelling of a name the descriptor already
    // owns; the name index would then see the same plugin claim a name twice.
    if let Some(alias) = aliases.iter().find(|alias| **alias == id) {
        return Err(format!("aliases must not repeat the id `{alias}`"));
    }
    let capabilities = match document.get("capabilities") {
        None => HarnessCapabilities {
            system_prompt: None,
            mcp_injection: false,
        },
        Some(N::Mapping(capabilities)) => {
            for (key, _) in capabilities {
                if !matches!(key.as_str(), "system_prompt" | "mcp_injection") {
                    return Err(format!("unknown field `capabilities.{key}`"));
                }
            }
            let system_prompt = match document.get("capabilities").and_then(|c| c.get("system_prompt")) {
                None => None,
                Some(N::Scalar(mode)) => Some(SystemPromptMode::parse(mode).ok_or_else(|| {
                    format!("capabilities.system_prompt: unknown value `{mode}` (expected one of override, append)")
                })?),
                Some(_) => return Err("capabilities.system_prompt must be a string".to_string()),
            };
            let mcp_injection = match document
                .get("capabilities")
                .and_then(|c| c.get("mcp_injection"))
            {
                None => false,
                Some(N::Scalar(flag)) if flag == "true" => true,
                Some(N::Scalar(flag)) if flag == "false" => false,
                Some(_) => return Err("capabilities.mcp_injection must be a boolean".to_string()),
            };
            HarnessCapabilities {
                system_prompt,
                mcp_injection,
            }
        }
        Some(_) => return Err("capabilities must be a mapping".to_string()),
    };

    Ok(HarnessDescriptor {
        id,
        aliases,
        transport: HarnessTransport::AcpStdio,
        command,
        args,
        env_allowlist,
        capabilities,
        vendor,
    })
}

fn required_scalar(document: &DocumentNode, key: &str) -> Result<String, String> {
    match document.get(key) {
        Some(DocumentNode::Scalar(value)) if !value.is_empty() => Ok(value.clone()),
        Some(DocumentNode::Null) | None => Err(format!("required field `{key}` is missing")),
        Some(_) => Err(format!("`{key}` must be a non-empty string")),
    }
}

/// An optional list of non-empty, non-blank strings.
///
/// A blank entry would become a name: an empty alias would make `resolve("")` succeed, and an
/// empty env name would be carried into the child environment allowlist.
fn non_empty_string_list(document: &DocumentNode, key: &str) -> Result<Vec<String>, String> {
    match document.get(key) {
        None => Ok(Vec::new()),
        Some(DocumentNode::Sequence(items)) => items
            .iter()
            .map(|item| match item {
                DocumentNode::Scalar(text) if !text.trim().is_empty() => Ok(text.clone()),
                DocumentNode::Scalar(_) => {
                    Err(format!("`{key}` entries must not be empty or blank"))
                }
                _ => Err(format!("`{key}` must be a list of strings")),
            })
            .collect(),
        Some(_) => Err(format!("`{key}` must be a list of strings")),
    }
}

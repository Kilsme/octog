// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Launch identity and effective tool surface for RFC 0057. These digests
//! describe an input to acceptance, never the result of an acceptance run.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::config::AcpEngineConfig;
use super::preset::AcpPreset;
use crate::contracts::harness::ReadinessReason::{self, AttestationFailed};
use crate::contracts::readiness::{ProbeRecord, release};
use crate::kernel::json_digest::canonical_sha256;
use crate::kernel::tool_registry::{InternalToolRegistry, SideEffect, TrackScope};

/// The exact package and release, independent of cache layout.
pub fn pin(preset: &AcpPreset) -> Result<(&'static str, &'static str), ReadinessReason> {
    let (package, version) = preset
        .args
        .last()
        .and_then(|arg| arg.rsplit_once('@'))
        .ok_or(AttestationFailed)?;
    release(version).ok_or(AttestationFailed)?;
    if package.is_empty() || !relative(package) {
        return Err(AttestationFailed);
    }
    Ok((package, version))
}

fn relative(path: &str) -> bool {
    !path.contains(['\\', ':'])
        && Path::new(path)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

fn regular_metadata(path: &Path) -> Result<fs::Metadata, ReadinessReason> {
    let meta = fs::symlink_metadata(path).map_err(|_| AttestationFailed)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(AttestationFailed);
        }
    }
    if meta.is_file() || meta.is_dir() {
        Ok(meta)
    } else {
        Err(AttestationFailed)
    }
}

/// Discovery inspects candidates before the recursive artifact walk. Apply
/// the same link checks here, including the scope directory of scoped packages.
pub(crate) fn package_manifest(modules: &Path, package: &str) -> Result<Vec<u8>, ReadinessReason> {
    const MAX_BYTES: u64 = 1024 * 1024;
    if !relative(package) || !regular_metadata(modules)?.is_dir() {
        return Err(AttestationFailed);
    }
    let mut path = modules.to_owned();
    for part in Path::new(package).components() {
        path.push(part);
        if !regular_metadata(&path)?.is_dir() {
            return Err(AttestationFailed);
        }
    }
    path.push("package.json");
    let original = regular_metadata(&path)?;
    if !original.is_file() || original.len() > MAX_BYTES {
        return Err(AttestationFailed);
    }
    let mut file = File::open(path).map_err(|_| AttestationFailed)?;
    let mut bytes = Vec::new();
    file.by_ref()
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| AttestationFailed)?;
    let after = file.metadata().map_err(|_| AttestationFailed)?;
    if bytes.len() as u64 != original.len()
        || after.len() != original.len()
        || after.modified().ok() != original.modified().ok()
    {
        return Err(AttestationFailed);
    }
    Ok(bytes)
}

fn file_digest(path: &Path) -> Result<String, ReadinessReason> {
    let original = regular_metadata(path)?;
    if !original.is_file() {
        return Err(AttestationFailed);
    }
    let mut file = File::open(path).map_err(|_| AttestationFailed)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 32768];
    loop {
        let n = file.read(&mut buffer).map_err(|_| AttestationFailed)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    let after = file.metadata().map_err(|_| AttestationFailed)?;
    if after.len() != original.len() || after.modified().ok() != original.modified().ok() {
        return Err(AttestationFailed);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Absolute runtime and package entry point used by the brain, bound to the
/// manifest. Launching npx again could select another copy or update the cache.
pub struct BridgeArtifact {
    node: PathBuf,
    entry: PathBuf,
    manifest: Value,
}

impl BridgeArtifact {
    /// Resolve a single cached node_modules tree. Reject links, special files,
    /// non-UTF-8 paths and unreadable subtrees instead of hashing partial
    /// input. npm creates `node_modules/.bin` launcher links (symlinks on
    /// Unix, scripts on Windows); they are discovery shims and never launched,
    /// so every `node_modules/.bin` is excluded while the manifest-selected
    /// entry point is attested directly. A `.bin` directory owned by a package
    /// is not an npm launcher directory and stays hashed.
    pub fn resolve(
        preset: &AcpPreset,
        modules: &Path,
        node: &Path,
    ) -> Result<Self, ReadinessReason> {
        let (package, version) = pin(preset)?;
        if !modules.is_absolute() || !node.is_absolute() || !regular_metadata(modules)?.is_dir() {
            return Err(AttestationFailed);
        }
        let runtime = file_digest(node)?;
        let manifest_name = format!("{package}/package.json");
        let mut pkg = None;
        let mut files = BTreeMap::new();
        let mut pending = vec![modules.to_owned()];
        while let Some(dir) = pending.pop() {
            for child in fs::read_dir(dir).map_err(|_| AttestationFailed)? {
                let path = child.map_err(|_| AttestationFailed)?.path();
                if regular_metadata(&path)?.is_dir() {
                    let is_npm_bin = path.file_name().is_some_and(|name| name == ".bin")
                        && path
                            .parent()
                            .and_then(Path::file_name)
                            .is_some_and(|name| name == "node_modules");
                    if is_npm_bin {
                        continue;
                    }
                    pending.push(path);
                    continue;
                }
                let name = path
                    .strip_prefix(modules)
                    .ok()
                    .and_then(Path::to_str)
                    .ok_or(AttestationFailed)?;
                let name = name.replace(std::path::MAIN_SEPARATOR, "/");
                if !relative(&name) {
                    return Err(AttestationFailed);
                }
                let digest = if name == manifest_name {
                    // Derive the entry point from exactly the bytes we attest.
                    let bytes = package_manifest(modules, package)?;
                    pkg = Some(
                        serde_json::from_slice::<Value>(&bytes).map_err(|_| AttestationFailed)?,
                    );
                    Sha256::digest(&bytes)
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect()
                } else {
                    file_digest(&path)?
                };
                if files.insert(name, digest).is_some() {
                    return Err(AttestationFailed);
                }
            }
        }
        let pkg = pkg.ok_or(AttestationFailed)?;
        if pkg["name"] != package || pkg["version"] != version {
            return Err(AttestationFailed);
        }
        let binary = package.rsplit('/').next().ok_or(AttestationFailed)?;
        let bin = pkg["bin"]
            .as_str()
            .or_else(|| pkg["bin"][binary].as_str())
            .ok_or(AttestationFailed)?;
        let bin = bin.strip_prefix("./").unwrap_or(bin);
        let entry = format!("{package}/{bin}");
        if !relative(bin) || !files.contains_key(&entry) {
            return Err(AttestationFailed);
        }
        Ok(Self {
            node: node.to_owned(),
            entry: modules.join(&entry),
            manifest: json!({"entry":entry, "node_sha256":runtime, "files":files}),
        })
    }

    /// Deterministic manifest, with paths relative to the resolved bundle.
    pub fn manifest(&self) -> &Value {
        &self.manifest
    }

    /// Includes the runtime, entry point and every transitive dependency.
    pub fn digest(&self) -> String {
        canonical_sha256(&self.manifest)
    }

    /// Check the independently resolved artifact before computing the surface.
    /// Only the composition root can select an inventory for a live session.
    pub fn check_digests(
        &self,
        record: &ProbeRecord,
        surface: impl FnOnce() -> Result<String, ReadinessReason>,
    ) -> Result<(), ReadinessReason> {
        if self.digest() != record.artifact_digest || surface()? != record.tool_surface_digest {
            return Err(AttestationFailed);
        }
        Ok(())
    }

    pub(crate) fn config(&self, workdir: &Path) -> Result<AcpEngineConfig, ReadinessReason> {
        Ok(
            AcpEngineConfig::new(self.node.to_str().ok_or(AttestationFailed)?, workdir)
                .arg(self.entry.to_str().ok_or(AttestationFailed)?),
        )
    }
}

/// Each source must be enumerated even when known to be empty.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// Tools embedded in the bridge.
    Native,
    /// Tools available through lazy discovery.
    Lazy,
    /// Effective MCP tools.
    Mcp,
    /// Plugin-provided tools.
    Plugin,
    /// Delegated operations.
    Delegation,
    /// The octog internal tool registry.
    Governed,
}

/// Unclassified side effects have no admissible representation.
#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// No external side effect.
    ReadOnly,
    /// Mutates durable orchestration state, such as consuming inbox entries.
    StateMutation,
    /// May write files.
    Filesystem,
    /// May invoke or control a process.
    Process,
    /// May transmit data.
    Network,
    /// May start or coordinate work elsewhere.
    Delegation,
}

/// One classified tool in effective launch order.
#[derive(Serialize)]
pub struct Capability<'a> {
    /// Exact tool identifier.
    pub name: &'a str,
    /// Side-effect classification required by the probe.
    pub effect: Effect,
}

/// Preserve both source and tool order. Every registered octog tool must be
/// accounted for, including its effective permissions and scopes. This function
/// computes a digest only. It cannot turn a supplied inventory into evidence.
pub fn tool_surface_digest(
    registry: &InternalToolRegistry,
    groups: &[(Source, &[Capability<'_>])],
) -> Result<String, ReadinessReason> {
    let mut sources = BTreeSet::new();
    let mut names = BTreeSet::new();
    let mut governed = Vec::new();
    for &(source, tools) in groups {
        if !sources.insert(source) || (source == Source::Native && tools.is_empty()) {
            return Err(AttestationFailed);
        }
        for tool in tools {
            if tool.name.trim().is_empty() || !names.insert(tool.name) {
                return Err(AttestationFailed);
            }
            if source == Source::Governed {
                let spec = registry.get(tool.name).ok_or(AttestationFailed)?;
                if spec.side_effect == SideEffect::Unknown
                    || (spec.side_effect == SideEffect::None) != (tool.effect == Effect::ReadOnly)
                {
                    return Err(AttestationFailed);
                }
                let track = match spec.track_scope {
                    TrackScope::Both => "both",
                    TrackScope::ChatOnly => "chat",
                    TrackScope::TaskOnly => "task",
                };
                governed.push(json!({"name":spec.name, "description":spec.description,
                    "track":track, "permission":spec.permission_level, "scopes":spec.required_scopes}));
            }
        }
    }
    let required = [
        Source::Native,
        Source::Lazy,
        Source::Mcp,
        Source::Plugin,
        Source::Delegation,
        Source::Governed,
    ];
    if !required.iter().all(|source| sources.contains(source)) || governed.len() != registry.len() {
        return Err(AttestationFailed);
    }
    Ok(canonical_sha256(
        &json!({"surface":groups, "registry":governed}),
    ))
}

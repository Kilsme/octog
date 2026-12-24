// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! YAML and directory Adapter for declarative agent specifications (RFC 0006 §1.1 F1).
//!
//! This is the only place `yaml_serde` appears. It turns a `config.yaml` into the pure
//! [`DocumentNode`] tree that `kernel::agent_spec_validation` checks, and walks an agent
//! directory (`config.yaml` + `agents/<name>/config.yaml`) into a compiled [`AgentSpec`] plus its
//! peers. Parsing is fail-closed before any schema rule runs (RFC 0006 §1.3):
//!
//! - a duplicate mapping key is a parse error (`yaml_serde::Mapping` keeps keys unique);
//! - a tagged node (`!foo …`) is rejected: tags have no meaning in this schema, so keeping one
//!   silently would be a way to smuggle structure past the typed pass;
//! - `apply_merge()` is never called, so a `<<: *anchor` merge key surfaces as an unknown key
//!   `<<` at its exact path instead of being expanded.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::adapters::skills::paths::is_link_metadata;
use crate::contracts::agent_spec::{AgentSpec, AgentSpecError, DocumentNode};
use crate::contracts::orchestration::AgentResolver;
use crate::kernel::agent_spec_validation::{self, AgentKind};

impl AgentResolver for AgentDirectory {
    fn resolve(&self, agent: &str) -> Option<AgentSpec> {
        self.peers.get(agent).cloned()
    }

    fn root_may_spawn(&self) -> bool {
        self.spec.spawn
    }

    fn list(&self) -> Vec<AgentSpec> {
        self.peers.values().cloned().collect()
    }
}

/// A compiled agent directory: the root spec and every `agents/<name>/config.yaml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentDirectory {
    /// The directory as given by the caller (not resolved).
    pub root: PathBuf,
    /// `config.yaml` at the directory root.
    pub spec: AgentSpec,
    /// Peers keyed by directory name, sorted.
    pub peers: BTreeMap<String, AgentSpec>,
}

impl AgentDirectory {
    /// Loads and compiles the directory at `root`.
    ///
    /// Reference integrity is enforced here because only the loader sees the filesystem:
    /// every `tools.agents` entry must have a peer, and a peer's `name` must equal its
    /// directory. Direct entries in `agents/` must not be links, even for unreferenced peers.
    /// Nothing is executed and nothing is written.
    pub fn load(root: &Path) -> Result<Self, AgentSpecError> {
        Self::load_located(root).map_err(|(_, error)| error)
    }

    /// Retain the file alongside the schema error for CLI diagnostics. The same dotted
    /// field can occur in every peer, and the kernel deliberately has no filesystem context.
    pub(crate) fn load_located(root: &Path) -> Result<Self, (PathBuf, AgentSpecError)> {
        let display = root.display().to_string();
        let compile = |dir: &Path, kind, name: Option<&str>| {
            let path = dir.join("config.yaml");
            parse_file(&path, &display)
                .and_then(|doc| agent_spec_validation::compile(&doc, kind, name))
                .map_err(|error| (path, error))
        };
        let spec = compile(root, AgentKind::Root, None)?;

        let mut peers = BTreeMap::new();
        let agents_dir = root.join("agents");
        let mut entries = match std::fs::read_dir(&agents_dir) {
            Ok(read) => read
                .map(|entry| entry.map(|entry| entry.path()))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| (agents_dir.clone(), directory(&display, &error)))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err((agents_dir, directory(&display, &error))),
        };
        entries.sort();
        for entry in entries {
            let metadata = entry
                .symlink_metadata()
                .map_err(|error| (entry.clone(), directory(&display, &error)))?;
            if is_link_metadata(&metadata) {
                let error = AgentSpecError::Directory {
                    path: entry.display().to_string(),
                    reason: "linked agent entries are not allowed".to_string(),
                };
                return Err((entry, error));
            }
            if !metadata.is_dir() {
                continue;
            }
            let name = entry
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| {
                    (
                        entry.clone(),
                        AgentSpecError::Directory {
                            path: display.clone(),
                            reason: "agent directory name is not UTF-8".to_string(),
                        },
                    )
                })?;
            let peer = compile(&entry, AgentKind::Peer, Some(name))?;
            peers.insert(name.to_string(), peer);
        }
        let existing: Vec<String> = peers.keys().cloned().collect();
        agent_spec_validation::check_agent_references(&spec, &existing)
            .map_err(|error| (root.join("config.yaml"), error))?;
        Ok(Self {
            root: root.to_path_buf(),
            spec,
            peers,
        })
    }
}

fn directory(display: &str, error: &std::io::Error) -> AgentSpecError {
    AgentSpecError::Directory {
        path: display.to_string(),
        reason: error.to_string(),
    }
}

/// Parses one YAML file into a [`DocumentNode`], applying the fail-closed rules above.
pub fn parse_file(path: &Path, display_root: &str) -> Result<DocumentNode, AgentSpecError> {
    let text = std::fs::read_to_string(path).map_err(|error| directory(display_root, &error))?;
    parse_str(&text, display_root)
}

/// Parses YAML text into a [`DocumentNode`]; see the module docs for the fail-closed rules.
pub fn parse_str(text: &str, display_root: &str) -> Result<DocumentNode, AgentSpecError> {
    let value: yaml_serde::Value =
        yaml_serde::from_str(text).map_err(|error| AgentSpecError::Directory {
            path: display_root.to_string(),
            reason: format!("invalid YAML: {error}"),
        })?;
    convert(&value, "", display_root)
}

fn convert(
    value: &yaml_serde::Value,
    path: &str,
    display_root: &str,
) -> Result<DocumentNode, AgentSpecError> {
    use yaml_serde::Value;
    match value {
        Value::Null => Ok(DocumentNode::Null),
        Value::Bool(flag) => Ok(DocumentNode::Scalar(flag.to_string())),
        Value::Number(number) => Ok(DocumentNode::Scalar(number.to_string())),
        Value::String(text) => Ok(DocumentNode::Scalar(text.clone())),
        Value::Sequence(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                out.push(convert(item, &format!("{path}[{index}]"), display_root)?);
            }
            Ok(DocumentNode::Sequence(out))
        }
        Value::Mapping(mapping) => {
            let mut out = Vec::with_capacity(mapping.len());
            for (key, value) in mapping {
                let key = match key {
                    Value::String(key) => key.clone(),
                    other => {
                        return Err(AgentSpecError::Directory {
                            path: display_root.to_string(),
                            reason: format!(
                                "invalid YAML: mapping keys must be strings, found {} at `{path}`",
                                kind_of(other)
                            ),
                        });
                    }
                };
                let child = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                out.push((key, convert(value, &child, display_root)?));
            }
            Ok(DocumentNode::Mapping(out))
        }
        Value::Tagged(tagged) => Err(AgentSpecError::Directory {
            path: display_root.to_string(),
            reason: format!(
                "invalid YAML: tag `{}` at `{path}` is not allowed (tags have no meaning in this schema)",
                tagged.tag
            ),
        }),
    }
}

fn kind_of(value: &yaml_serde::Value) -> &'static str {
    use yaml_serde::Value;
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Sequence(_) => "a sequence",
        Value::Mapping(_) => "a mapping",
        Value::Tagged(_) => "a tagged value",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_keys_are_parse_errors() {
        let error = parse_str("name: a\nname: b\n", "test").expect_err("duplicate key");
        let AgentSpecError::Directory { reason, .. } = error else {
            panic!("expected a directory/YAML error");
        };
        assert!(reason.contains("duplicate"), "{reason}");
    }

    #[test]
    fn tagged_nodes_are_rejected() {
        let error = parse_str("name: !injected value\n", "test").expect_err("tag");
        let AgentSpecError::Directory { reason, .. } = error else {
            panic!("expected a directory/YAML error");
        };
        assert!(reason.contains("tag `!injected`"), "{reason}");
    }

    #[test]
    fn merge_keys_are_not_applied_and_surface_as_unknown_keys() {
        let base = "defaults: &base\n  cwd: .\nos_env:\n  <<: *base\n";
        let document = parse_str(base, "test").expect("parses without merge expansion");
        let os_env = document.get("os_env").expect("os_env");
        assert!(
            os_env.keys().contains(&"<<"),
            "the merge key must stay literal: {:?}",
            os_env.keys()
        );
        assert!(os_env.get("cwd").is_none(), "the merge must not be applied");
    }

    #[test]
    fn scalars_keep_their_text_form() {
        let document = parse_str("a: 1\nb: true\nc: hello\n", "test").expect("parses");
        assert_eq!(
            document.get("a"),
            Some(&DocumentNode::Scalar("1".to_string()))
        );
        assert_eq!(
            document.get("b"),
            Some(&DocumentNode::Scalar("true".to_string()))
        );
        assert_eq!(
            document.get("c"),
            Some(&DocumentNode::Scalar("hello".to_string()))
        );
    }
}

// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Builders for the unified YAML settings file, shared by the integration suites that need a
//! valid `evolution` block to reach the pipeline under test.

/// Docker Sandbox limits for `evolution.tool`.
pub struct ToolLimits {
    /// CPU fraction granted to the verification container.
    pub cpu_count: f64,
    /// Memory granted to the verification container, in bytes.
    pub memory_bytes: u64,
    /// Process count granted to the verification container.
    pub process_limit: u64,
    /// Wall-clock budget of one verification, in milliseconds.
    pub timeout_millis: u64,
}

/// One feed signal source plus a complete `evolution` mapping (RFC 0268) in strict YAML.
///
/// `allowed_paths` is a single prefix; every Phase 21 suite needs exactly one.
pub fn evolution_yaml(stable_commit: &str, allowed_path: &str, tool: Option<ToolLimits>) -> String {
    let tool = tool.map_or_else(String::new, |tool| {
        format!(
            "  tool:\n    cpu_count: {}\n    memory_bytes: {}\n    process_limit: {}\n    timeout_millis: {}\n",
            tool.cpu_count, tool.memory_bytes, tool.process_limit, tool.timeout_millis
        )
    });
    format!(
        concat!(
            "signal_sources:\n",
            "  - id: docs\n",
            "    kind: feed\n",
            "    feed_url: https://example.com/feed.json\n",
            "evolution:\n",
            "  skills_dir: skills\n",
            "  audit_repo_dir: evolution-audit\n",
            "  tools_registry: tools/registry.json\n",
            "  worktree_root: worktrees\n",
            "{tool}",
            "  core:\n",
            "    stable_commit: '{commit}'\n",
            "    allowed_paths:\n",
            "      - '{path}'\n",
            "    gate_timeout_millis: 1800000\n",
            "    worktree_retention_millis: 604800000\n",
        ),
        tool = tool,
        commit = stable_commit,
        path = allowed_path
    )
}

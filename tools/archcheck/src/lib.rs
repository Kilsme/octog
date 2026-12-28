// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Architecture boundary checker (spec §3.2, §4.6, §16 Phase 0 dependency scope).
//!
//! Eight things are checked:
//!
//! 1. Layer dependency direction: `contracts/` depends on no upper layer; `domain/` depends only
//!    on `contracts`; `kernel/` depends only on `contracts` and `domain`; `runtime/` does not
//!    depend on `adapters/`; `adapters/` does not depend back on `runtime`; `bootstrap/` may wire
//!    everything, but only `bootstrap/composition_root.rs` may name a concrete adapter
//!    (§3.2 item 6).
//! 2. `contracts/` purity: no path or type from a driver crate, and no dependency outside the
//!    allowlist (§4.6).
//! 3. The storage driver appears only in `adapters/storage/` (§3.2 item 5).
//! 4. Phase 0 dependency scope: the dependencies of every product crate manifest under `crates/`
//!    stay within the allowlist in §16.
//! 5. The root `Cargo.toml` must `exclude` `reference/`.
//! 6. Supervisor isolation (RFC 0269 §11, rules R1–R4): `crates/octog-supervisor` depends only on
//!    its own allow-list and never on octog, a storage driver or a protocol SDK, and no
//!    other product crate depends on it.
//! 7. Spec §3.1 conformance: every path in the architecture tree must exist with the declared
//!    type (file or directory), except entries marked `[planned]`, which are skipped.
//!
//! Layer references are read from the whole file, not only from `use` statements: inline paths
//! such as `crate::adapters::storage::SqliteRepo::new()` are dependencies too. Paths are resolved
//! against the module path of the file plus every inline `mod name { … }` block that surrounds
//! them, so `super` is counted from where it is written: inside `mod nested { … }` one `super`
//! reaches the file's module, not its parent. Module names are read as Unicode identifiers, since
//! Rust accepts `mod λόγος { … }` as readily as `mod nested { … }`.
//!
//! Raw identifiers are normalised first (`crate::r#adapters` is `crate::adapters`), because they
//! are a legal spelling and must not be a cheaper one. Root aliases are normalised the same way:
//! after `use crate as k;` (or `extern crate self as k;`, `use crate::{self as k}`), `k::adapters`
//! is `crate::adapters`, and a `self` / `super` alias resolves against the `use` site.
//!
//! Macro token trees are skipped as a unit. A `mod` written inside `macro_rules!` only becomes a
//! module where the macro is expanded, and a `super` there resolves against the expansion site, so
//! neither belongs to the file it is written in. Those `super` chains are left unjudged rather than
//! guessed from the definition site — a wrong module path reports a dependency that does not exist,
//! and reporting nothing is the honest answer for code the checker cannot see through. `crate::` and
//! own-name paths are still judged inside a macro body, because they mean the same thing wherever
//! the macro expands.
//!
//! Counting a `super` chain from the written position also reaches the root of a file that *is* the
//! root (`src/lib.rs`, `src/main.rs`), which the earlier file-path-only reading skipped entirely.
//! So this rule both removes invented dependencies and adds real ones at the crate root.
//!
//! Product crates are discovered from the filesystem rather than from a fixed path: every
//! directory under `crates/` that declares a `Cargo.toml` is scanned, so a crate added in a later
//! phase is covered without editing this checker, and a crate directory without `src/` aborts the
//! run instead of being skipped. `tools/` is tooling, not a product crate, and is never scanned.
//!
//! `reference/` is an external snapshot that is not compiled, so it is skipped implicitly: the
//! scanner only walks the root package's `src/` (when the root manifest declares `[package]`,
//! RFC 0291) and `crates/*/src`.
//!
//! `tests/fixtures/` holds the regression corpus; `FIXTURES.md` records where each expectation
//! comes from and which review finding it pins down.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use toml::Value;

mod spec_conformance;

pub mod isolation;

/// Outcome of one checker run: everything a process-level caller can observe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// Process exit code: `0` when the architecture is clean, `1` when it is not.
    pub exit_code: u8,
    /// Text written to stdout. Empty when the check failed.
    pub stdout: String,
    /// Text written to stderr. Empty when the check passed.
    pub stderr: String,
}

/// Layers each layer may depend on (itself included). `""` stands for `lib.rs` / `main.rs`
/// directly under `src`.
const LAYER_DEPS: &[(&str, &[&str])] = &[
    ("contracts", &["contracts"]),
    ("domain", &["contracts", "domain"]),
    ("kernel", &["contracts", "domain", "kernel"]),
    ("runtime", &["contracts", "domain", "kernel", "runtime"]),
    ("adapters", &["contracts", "domain", "kernel", "adapters"]),
    (
        "bootstrap",
        &[
            "contracts",
            "domain",
            "kernel",
            "runtime",
            "adapters",
            "bootstrap",
        ],
    ),
    ("", &["contracts", "bootstrap"]),
];

/// `bootstrap/` files other than the composition root. Spec §3.2 item 6 makes
/// `composition_root.rs` the only place allowed to name a concrete adapter, so every other
/// bootstrap file may reach `runtime` and below but not `adapters`.
const BOOTSTRAP_WITHOUT_ADAPTERS: &[&str] =
    &["contracts", "domain", "kernel", "runtime", "bootstrap"];

/// Layer directory whose wiring rights depend on the file.
const BOOTSTRAP_LAYER: &str = "bootstrap";

/// The only file that may wire concrete adapters (spec §3.2 item 6).
const COMPOSITION_ROOT_FILE: &str = "composition_root.rs";

/// Why each layer exists, quoted in violation messages.
const LAYER_HINT: &[(&str, &str)] = &[
    (
        "contracts",
        "Ports and shared types are the core boundary and must not depend on host layers.",
    ),
    (
        "domain",
        "Domain logic must stay IO-free and infrastructure-free so it can be tested exhaustively.",
    ),
    (
        "kernel",
        "kernel carries local rules only; it must not depend on runtime / adapters.",
    ),
    (
        "runtime",
        "runtime reaches infrastructure through Ports; it must not depend on adapters directly.",
    ),
    (
        "adapters",
        "adapters implement Ports and must not depend back on runtime.",
    ),
    (
        "bootstrap",
        "bootstrap assembles the application; only composition_root.rs may name concrete adapters.",
    ),
    (
        "",
        "the crate root (lib.rs / main.rs) only declares modules and starts the program; it carries no business logic.",
    ),
];

/// External crates `contracts/` may use (anything else counts as a boundary violation).
const CONTRACTS_ALLOWED_EXTERNAL: &[&str] = &[
    "serde",
    "thiserror",
    "async_trait",
    "tokio",
    "tokio_util",
    "tracing",
];

/// One phase of the delivery plan and the dependencies it makes available (spec §15.2, §16).
///
/// Rows are **cumulative**: phase `N` lists every dependency introduced in phases `<= N`, so a
/// single lookup answers "may a product crate use this crate now?". Reading a row as "what phase
/// `N` adds" would make every later phase restate the earlier ones and invite contradictions.
struct PhaseScope {
    phase: u32,
    deps: &'static [&'static str],
    dev_deps: &'static [&'static str],
}

/// Target restrictions layered on top of a phase's crate-name allowlist.
struct PhaseTargetScope {
    phase: u32,
    windows_only_deps: &'static [&'static str],
}

/// Dependencies whose phase authorization is narrower than their crate name.
const PHASE_TARGET_SCOPES: &[PhaseTargetScope] = &[PhaseTargetScope {
    phase: 19,
    windows_only_deps: &["cap-primitives"],
}];

/// The delivery plan's dependency allowlists, one row per phase (spec §16).
///
/// Adding a dependency means adding it to the phase that introduces it **and** bumping
/// `[workspace.metadata.octog] phase` in the root manifest to that phase in the same PR. The
/// phase number is not inferred from the table's last row: a repository that has not declared a
/// phase is still at Phase 0, so nothing later can be used by accident.
const PHASE_SCOPES: &[PhaseScope] = &[
    PhaseScope {
        phase: 0,
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
        ],
        dev_deps: &[
            "serde_json",
            "tempfile",
            "tokio",
            "async-trait",
            "http-body-util",
            "tower",
            "futures-util",
            "tokio-stream",
        ],
    },
    PhaseScope {
        phase: 1,
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
            // Phase 1 introduces the two engines (spec §15.2, RFC 0012).
            "agent-client-protocol",
            "reqwest",
            // Process-group signalling for ACP child reclamation (spec §15.2). Unix only: Windows
            // has no process groups, so the dependency is target-conditional.
            "rustix",
        ],
        dev_deps: &["serde_json", "tempfile", "tokio", "async-trait"],
    },
    PhaseScope {
        phase: 2,
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
            "agent-client-protocol",
            "reqwest",
            // Phase 2 introduces the MCP server (spec §15.2).
            "rmcp",
            // Phase 2 introduces CSPRNG Bearer Tokens (spec §6.2).
            "getrandom",
            // Phase 1 process signal remains for ACP child reclamation.
            "rustix",
        ],
        dev_deps: &["serde_json", "tempfile", "tokio", "async-trait"],
    },
    PhaseScope {
        phase: 3,
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
            "agent-client-protocol",
            "reqwest",
            "rustix",
            "rmcp",
            // Inherited from Phase 2 CSPRNG Bearer Tokens.
            "getrandom",
        ],
        dev_deps: &["serde_json", "tempfile", "tokio", "async-trait"],
    },
    PhaseScope {
        phase: 4,
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
            "agent-client-protocol",
            "reqwest",
            "rustix",
            "rmcp",
            // Phase 4 introduces SQLite and the content digest (spec §15.2).
            "sqlx",
            "sha2",
            "getrandom",
        ],
        dev_deps: &["serde_json", "tempfile", "tokio", "async-trait"],
    },
    PhaseScope {
        phase: 5,
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
            "agent-client-protocol",
            "reqwest",
            "rustix",
            "rmcp",
            "getrandom",
            "sqlx",
            "sha2",
        ],
        dev_deps: &["serde_json", "tempfile", "tokio", "async-trait"],
    },
    PhaseScope {
        phase: 6,
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
            "agent-client-protocol",
            "reqwest",
            "rustix",
            "rmcp",
            "getrandom",
            "sqlx",
            "sha2",
            // Phase 6 introduces the HTTP entry point (spec §15.2).
            "axum",
            "futures-util",
            "tokio-stream",
        ],
        dev_deps: &[
            "serde_json",
            "tempfile",
            "tokio",
            "async-trait",
            "http-body-util",
            "tower",
            "futures-util",
            "tokio-stream",
        ],
    },
    PhaseScope {
        phase: 7,
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
            "agent-client-protocol",
            "reqwest",
            "rustix",
            "rmcp",
            "getrandom",
            "sqlx",
            "sha2",
            "axum",
            "futures-util",
            "tokio-stream",
            // Phase 7 may use the test runner when implementation starts.
            "cargo-nextest",
        ],
        dev_deps: &[
            "serde_json",
            "tempfile",
            "tokio",
            "async-trait",
            "http-body-util",
            "tower",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
    },
    PhaseScope {
        phase: 8,
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
            "agent-client-protocol",
            "reqwest",
            "rustix",
            "rmcp",
            "getrandom",
            "sqlx",
            "sha2",
            "axum",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
        dev_deps: &[
            "serde_json",
            "tempfile",
            "tokio",
            "async-trait",
            "http-body-util",
            "tower",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
    },
    PhaseScope {
        phase: 9,
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
            "agent-client-protocol",
            "reqwest",
            "rustix",
            "rmcp",
            "getrandom",
            "sqlx",
            "sha2",
            "axum",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
        dev_deps: &[
            "serde_json",
            "tempfile",
            "tokio",
            "async-trait",
            "http-body-util",
            "tower",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
    },
    PhaseScope {
        phase: 10,
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
            "agent-client-protocol",
            "reqwest",
            "rustix",
            "rmcp",
            "getrandom",
            "sqlx",
            "sha2",
            "axum",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
        dev_deps: &[
            "serde_json",
            "tempfile",
            "tokio",
            "async-trait",
            "http-body-util",
            "tower",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
    },
    PhaseScope {
        phase: 11,
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
            "agent-client-protocol",
            "reqwest",
            "rustix",
            "rmcp",
            "getrandom",
            "sqlx",
            "sha2",
            "axum",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
        dev_deps: &[
            "serde_json",
            "tempfile",
            "tokio",
            "async-trait",
            "http-body-util",
            "tower",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
    },
    PhaseScope {
        phase: 12,
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
            "agent-client-protocol",
            "reqwest",
            "rustix",
            "rmcp",
            "getrandom",
            "sqlx",
            "sha2",
            "axum",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
        dev_deps: &[
            "serde_json",
            "tempfile",
            "tokio",
            "async-trait",
            "http-body-util",
            "tower",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
    },
    PhaseScope {
        phase: 13,
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
            "agent-client-protocol",
            "reqwest",
            "rustix",
            "rmcp",
            "getrandom",
            "sqlx",
            "sha2",
            "axum",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
        dev_deps: &[
            "serde_json",
            "tempfile",
            "tokio",
            "async-trait",
            "http-body-util",
            "tower",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
    },
    PhaseScope {
        phase: 14,
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
            "agent-client-protocol",
            "reqwest",
            "rustix",
            "rmcp",
            "getrandom",
            "sqlx",
            "sha2",
            "axum",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
        dev_deps: &[
            "serde_json",
            "tempfile",
            "tokio",
            "async-trait",
            "http-body-util",
            "tower",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
    },
    PhaseScope {
        phase: 15,
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
            "agent-client-protocol",
            "reqwest",
            "rustix",
            "rmcp",
            "getrandom",
            "sqlx",
            "sha2",
            "axum",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
        dev_deps: &[
            "serde_json",
            "tempfile",
            "tokio",
            "async-trait",
            "http-body-util",
            "tower",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
    },
    PhaseScope {
        phase: 16,
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
            "agent-client-protocol",
            "reqwest",
            "rustix",
            "rmcp",
            "getrandom",
            "sqlx",
            "sha2",
            "axum",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
        dev_deps: &[
            "serde_json",
            "tempfile",
            "tokio",
            "async-trait",
            "http-body-util",
            "tower",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
    },
    PhaseScope {
        phase: 17,
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
            "agent-client-protocol",
            "reqwest",
            "rustix",
            "rmcp",
            "getrandom",
            "sqlx",
            "sha2",
            "axum",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
        dev_deps: &[
            "serde_json",
            "tempfile",
            "tokio",
            "async-trait",
            "http-body-util",
            "tower",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
    },
    PhaseScope {
        phase: 18,
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
            "agent-client-protocol",
            "reqwest",
            "rustix",
            "rmcp",
            "getrandom",
            "sqlx",
            "sha2",
            "axum",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
        dev_deps: &[
            "serde_json",
            "tempfile",
            "tokio",
            "async-trait",
            "http-body-util",
            "tower",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
    },
    PhaseScope {
        phase: 19,
        // Phase 19 (Zero-Cost signal ingestion, RFC 0229) enables `tokio/net` and `rustix/fs` on
        // Unix. A3 adds exactly one Windows-only crate for audited handle-relative opens and
        // file identity; features are not part of this allowlist, which judges crate names.
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
            "agent-client-protocol",
            "reqwest",
            "rustix",
            "rmcp",
            "getrandom",
            "sqlx",
            "sha2",
            "axum",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
            "cap-primitives",
        ],
        dev_deps: &[
            "serde_json",
            "tempfile",
            "tokio",
            "async-trait",
            "http-body-util",
            "tower",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
    },
    PhaseScope {
        phase: 21,
        // Phase 21 (Controlled Evolution) introduces no dependency: it reuses the Worktree,
        // Sandbox and approval contracts already allowed above. The row exists so that
        // `phase = 21` is a declared phase; its cumulative set is identical to Phase 19, and the
        // Windows-only restriction on `cap-primitives` still comes from `PHASE_TARGET_SCOPES`.
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
            "agent-client-protocol",
            "reqwest",
            "rustix",
            "rmcp",
            "getrandom",
            "sqlx",
            "sha2",
            "axum",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
            "cap-primitives",
        ],
        dev_deps: &[
            "serde_json",
            "tempfile",
            "tokio",
            "async-trait",
            "http-body-util",
            "tower",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
    },
    PhaseScope {
        phase: 22,
        // Phase 22 (Immutable Process Supervisor) introduces no dependency either: the cumulative
        // set is identical to Phase 21. The narrower Supervisor allowlist (RFC 0269 §11 R1) is a
        // per-crate rule on top of this row, not a second phase.
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
            "agent-client-protocol",
            "reqwest",
            "rustix",
            "rmcp",
            "getrandom",
            "sqlx",
            "sha2",
            "axum",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
            "cap-primitives",
        ],
        dev_deps: &[
            "serde_json",
            "tempfile",
            "tokio",
            "async-trait",
            "http-body-util",
            "tower",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
    },
    PhaseScope {
        phase: 23,
        // Phase 23 (Declarative Agents, RFC 0006) adds exactly one dependency: `yaml_serde`
        // (exact pin `=0.10.7`, spec §15.2), used only by the Adapter that parses an agent
        // declaration directory. Everything else is the Phase 22 cumulative set.
        deps: &[
            "tokio",
            "tokio-util",
            "async-trait",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
            "tracing",
            "uuid",
            "agent-client-protocol",
            "reqwest",
            "rustix",
            "rmcp",
            "getrandom",
            "sqlx",
            "sha2",
            "axum",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
            "cap-primitives",
            "yaml_serde",
        ],
        dev_deps: &[
            "serde_json",
            "tempfile",
            "tokio",
            "async-trait",
            "http-body-util",
            "tower",
            "futures-util",
            "tokio-stream",
            "cargo-nextest",
        ],
    },
];

/// Phase declared in `[workspace.metadata.octog] phase`, or Phase 0 when the key is absent.
///
/// Absence means Phase 0 rather than "the newest row": a missing declaration can only make the
/// gate stricter, never more permissive, so an unfinished or reverted manifest fails closed.
const DEFAULT_PHASE: u32 = 0;

/// Path roots that are never external crates. The crate's own name is not listed here: it is
/// derived from the manifest per crate, so a second product crate does not need a code change.
const BUILTIN_ROOTS: &[&str] = &["crate", "self", "super", "std", "core", "alloc"];

/// Prefix of the only directory allowed to touch the storage driver (spec §3.2 item 5).
const STORAGE_PREFIX: &str = "adapters/storage";

/// The process Supervisor (RFC 0269 §11), matched by `package.name` like every other crate here.
const SUPERVISOR_CRATE: &str = "octog_supervisor";

/// Rule R1 (RFC 0269 §11): the only crates `crates/octog-supervisor` may depend on.
const SUPERVISOR_ALLOWED_DEPS: &[&str] = &[
    "tokio",
    "tokio-util",
    "serde",
    "serde_json",
    // The unified configuration parser (RFC 0269 §4b YAML amendment), at the root package's pin.
    "yaml_serde",
    "thiserror",
    "anyhow",
    "tracing",
    "reqwest",
    "getrandom",
];

/// Rule R1, test side (RFC 0269 §11): the Supervisor's allowed `[dev-dependencies]`.
const SUPERVISOR_ALLOWED_DEV_DEPS: &[&str] = &["serde_json", "tempfile", "tokio"];

/// Rule R2 (RFC 0269 §11): the Supervisor must not depend on the business Runtime.
const SUPERVISOR_FORBIDDEN_BUSINESS_DEPS: &[&str] = &["octog"];

/// Rule R4 (RFC 0269 §11): the storage drivers and protocol SDKs the Supervisor must never name.
const SUPERVISOR_FORBIDDEN_STORAGE_AND_SDK_DEPS: &[&str] =
    &["sqlx", "rusqlite", "rmcp", "agent-client-protocol", "axum"];

/// A `root::` in path position, e.g. `serde_json::json!` or `sqlx::query`.
static PATH_IDENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b([A-Za-z_][A-Za-z0-9_]*)\s*::").expect("path identifier regex is valid")
});

/// A `use` statement; the captured group is everything between `use` and `;`.
static USE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\buse\s+([^;]+);").expect("use regex is valid"));

/// `extern crate self as name;`, the other spelling that renames the crate root.
static EXTERN_SELF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\bextern\s+crate\s+self\s+as\s+([^;]+);").expect("extern self regex is valid")
});

/// First identifier of a `use` item. A raw identifier (`use r#serde_json::json;`) captures the
/// name without the `r#` prefix, so the two spellings are judged identically.
static IDENT_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:r#)?([A-Za-z_][A-Za-z0-9_]*)").expect("ident regex is valid")
});

/// Spec §4.6: implementation details that must not appear in `contracts/`.
///
/// The patterns run over comment- and literal-free code, so they also match inline paths
/// (`SqlitePool::connect`, `sqlx::query!`) and not only `use` statements.
static FORBIDDEN_IN_CONTRACTS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    vec![
        (Regex::new(r"\bsqlx\b").expect("regex"), "sqlx"),
        (Regex::new(r"\brusqlite\b").expect("regex"), "rusqlite"),
        (Regex::new(r"\bSqlitePool\b").expect("regex"), "SqlitePool"),
        (
            Regex::new(r"\bSqliteConnection\b").expect("regex"),
            "SqliteConnection",
        ),
        (
            Regex::new(r"\bTransaction<").expect("regex"),
            "a transaction handle",
        ),
        (Regex::new(r"\bRow\b").expect("regex"), "a driver Row type"),
        (Regex::new(r"\breqwest\b").expect("regex"), "reqwest"),
        (Regex::new(r"\brmcp\b").expect("regex"), "rmcp"),
        (
            Regex::new(r"\bagent_client_protocol\b").expect("regex"),
            "agent_client_protocol",
        ),
    ]
});

/// The storage driver may appear only under `adapters/storage/` (spec §3.2 item 5).
static STORAGE_ONLY: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    vec![
        (Regex::new(r"\bsqlx\b").expect("regex"), "sqlx"),
        (Regex::new(r"\brusqlite\b").expect("regex"), "rusqlite"),
    ]
});

/// One product crate: the workspace root when its `Cargo.toml` declares a `[package]` table, or
/// a directory under `crates/` that declares a `Cargo.toml`.
///
/// The set is discovered from the filesystem, not hardcoded. A hardcoded path would silently
/// exempt the second product crate a later phase adds, and the gate exists to catch exactly that
/// kind of future violation.
struct ProductCrate {
    /// Package name normalized for use as a path root (`octog-supervisor` → `octog_supervisor`).
    name: String,
    src: PathBuf,
    manifest: PathBuf,
}

/// Every product crate: the root package first (when the root manifest has a `[package]` table),
/// then every crate under `crates/`, sorted by directory so findings have a stable order.
///
/// `tools/` is tooling rather than a product crate and never appears here. A `crates/` directory
/// without a `Cargo.toml` is not a crate; a crate without `src/` is reported by `run`. A virtual
/// root manifest (no `[package]`) contributes no crate, so product crates under `crates/` are
/// discovered exactly as before.
///
/// A workspace without a `crates/` directory simply has no isolated product crate. Any other
/// read error is reported instead of being treated as "no crate": with a root package present,
/// silently dropping `crates/` would let the Supervisor escape its isolation checks.
fn product_crates(root: &Path) -> Result<Vec<ProductCrate>, String> {
    let root_package = is_package_manifest(&root.join("Cargo.toml"));
    let root_package = root_package.then(|| root.to_path_buf());
    let entries = match std::fs::read_dir(root.join("crates")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(finish_product_crates(root_package, Vec::new()));
        }
        Err(error) => return Err(format!("crates/ directory cannot be read: {error}")),
    };
    let mut dirs: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("crates/ entry cannot be read: {error}"))?;
        let path = entry.path();
        if path.is_dir() && path.join("Cargo.toml").is_file() {
            dirs.push(path);
        }
    }
    dirs.sort();
    Ok(finish_product_crates(root_package, dirs))
}

/// Turns the discovered crate directories into descriptors; the root package stays first.
fn finish_product_crates(root_package: Option<PathBuf>, dirs: Vec<PathBuf>) -> Vec<ProductCrate> {
    root_package
        .into_iter()
        .chain(dirs)
        .map(|dir| {
            let manifest = dir.join("Cargo.toml");
            let name = package_name(&manifest).unwrap_or_else(|| {
                dir.file_name()
                    .map(|name| name.to_string_lossy().replace('-', "_"))
                    .unwrap_or_default()
            });
            ProductCrate {
                name,
                src: dir.join("src"),
                manifest,
            }
        })
        .collect()
}

/// Whether a manifest declares a `[package]` table, i.e. belongs to a crate rather than to a
/// virtual workspace. The name is not required here: a root package whose name is missing or
/// malformed is still scanned and reported, never skipped. A root manifest that cannot be
/// parsed is not a package here; the workspace check in `run` then fails closed on it.
fn is_package_manifest(manifest: &Path) -> bool {
    std::fs::read_to_string(manifest)
        .ok()
        .and_then(|text| toml::from_str::<Value>(&text).ok())
        .is_some_and(|value| value.get("package").is_some())
}

/// `package.name` of a manifest, normalized for path use. `None` when it cannot be read or parsed;
/// the manifest itself is validated later, where a parse failure is a violation rather than a
/// silent fallback.
fn package_name(manifest: &Path) -> Option<String> {
    let text = std::fs::read_to_string(manifest).ok()?;
    let value: Value = toml::from_str(&text).ok()?;
    let name = value.get("package")?.get("name")?.as_str()?;
    Some(name.replace('-', "_"))
}

/// Keywords that start a crate-relative path: `crate`, the crate's own name, `super` and `self`,
/// plus every alias declared in the file that the regex is built for.
///
/// The own name is included because `future_crate::domain::…` is the same dependency as
/// `crate::domain::…`; leaving it out would make the alias a bypass. An alias name is included
/// for the same reason: `use crate as k;` makes `k::domain::…` the third spelling.
fn path_root_regex(own_name: &str, aliases: &[RootAlias]) -> Regex {
    let mut heads = vec![
        "crate".to_string(),
        regex::escape(own_name),
        "super".to_string(),
        "self".to_string(),
    ];
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for alias in aliases {
        if alias.name == own_name || BUILTIN_ROOTS.contains(&alias.name.as_str()) {
            continue;
        }
        if seen.insert(alias.name.as_str()) {
            heads.push(regex::escape(&alias.name));
        }
    }
    Regex::new(&format!(r"\b(?:{})\b", heads.join("|"))).expect("path root regex")
}

/// What a `use … as …` alias points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AliasBase {
    /// `use crate as k;` and `extern crate self as k;`: the crate root.
    CrateRoot,
    /// `use self as k;`: the module that holds the `use`.
    Module,
    /// `use super as k;`: that module's parent.
    Parent,
}

/// One alias that renames a path root.
///
/// `use crate as k;` makes `k::adapters::…` the same dependency as `crate::adapters::…`. `k` is
/// not a built-in root, so without this record the path resolves to nothing and the dependency
/// disappears, which would make the alias a cheaper spelling of the violation than the plain one.
struct RootAlias {
    /// Alias name, without any `r#` prefix.
    name: String,
    /// What the alias points at.
    base: AliasBase,
    /// Byte offset of the `use` (or `extern crate`) keyword, so a `self` / `super` alias resolves
    /// against the module where it is written.
    offset: usize,
}

/// Aliases in `code` that rename `crate`, `self` or `super`.
///
/// Scope is approximated per file: an alias counts as visible throughout the file it appears in,
/// including sibling inline `mod` blocks. That can only add a finding, never drop one, and
/// under-reporting is the failure mode a gate cannot afford.
fn root_aliases(code: &str) -> Vec<RootAlias> {
    let mut aliases = Vec::new();

    for caps in USE_RE.captures_iter(code) {
        let Some(statement) = caps.get(0) else {
            continue;
        };
        let Some((name, base)) = root_alias_of(&caps[1]) else {
            continue;
        };
        aliases.push(RootAlias {
            name,
            base,
            offset: statement.start(),
        });
    }

    // `extern crate self as k;` renames the crate root without starting with `use`.
    for caps in EXTERN_SELF_RE.captures_iter(code) {
        let Some(alias) = caps
            .get(1)
            .and_then(|rest| parse_ident(rest.as_str().trim(), 0))
        else {
            continue;
        };
        aliases.push(RootAlias {
            name: alias.0,
            base: AliasBase::CrateRoot,
            offset: caps.get(0).map_or(0, |mat| mat.start()),
        });
    }

    aliases
}

/// Reads the body of one `use` statement as a root alias, when it is one.
///
/// Covers `use crate as k;`, `use self as k;`, `use super as k;` and the grouped form
/// `use crate::{self as k, …}`. Any other `use` is a plain path, not an alias.
fn root_alias_of(text: &str) -> Option<(String, AliasBase)> {
    let (base, rest) = strip_root_keyword(text.trim())?;
    let rest = rest.trim_start();

    if let Some(group) = rest.strip_prefix("::") {
        let group = group.trim_start().strip_prefix('{')?.strip_suffix('}')?;
        return split_top_level(group).into_iter().find_map(|item| {
            let item = item.trim().strip_prefix("self")?;
            let (name, _) = parse_ident(strip_as(item)?, 0)?;
            Some((name, base))
        });
    }

    let (name, _) = parse_ident(strip_as(rest)?, 0)?;
    Some((name, base))
}

/// Splits the leading `crate` / `self` / `super` off a `use` body.
fn strip_root_keyword(text: &str) -> Option<(AliasBase, &str)> {
    const HEADS: [(&str, AliasBase); 3] = [
        ("crate", AliasBase::CrateRoot),
        ("self", AliasBase::Module),
        ("super", AliasBase::Parent),
    ];
    for (keyword, base) in HEADS {
        let Some(rest) = text.strip_prefix(keyword) else {
            continue;
        };
        if rest.chars().next().is_some_and(is_ident_continue_char) {
            continue;
        }
        return Some((base, rest));
    }
    None
}

/// Splits the `as` keyword off the remainder of an alias item.
fn strip_as(text: &str) -> Option<&str> {
    let rest = text.trim_start().strip_prefix("as")?;
    if rest.chars().next().is_some_and(is_ident_continue_char) {
        return None;
    }
    Some(rest.trim_start())
}

/// Whether the token at `offset` is a path segment rather than a path root.
///
/// `crate::k::adapters` mentions `k` as a segment; only a root position starts a path. Treating
/// the segment as the alias would invent a dependency on whatever follows it.
fn preceded_by_path_separator(code: &str, offset: usize) -> bool {
    code.get(..offset)
        .is_some_and(|before| before.trim_end().ends_with("::"))
}

/// Dependency names declared by the product crate, normalized for use as path roots
/// (`async-trait` is imported as `async_trait`).
#[derive(Default)]
struct DeclaredDependencies {
    roots: BTreeSet<String>,
}

impl DeclaredDependencies {
    fn insert(&mut self, name: &str) {
        self.roots.insert(name.to_string());
        self.roots.insert(name.replace('-', "_"));
    }

    fn contains(&self, root: &str) -> bool {
        self.roots.contains(root)
    }
}

/// One `crate::` / `octog::` / `super::` reference and the layer it resolves to.
struct LayerReference {
    offset: usize,
    layer: String,
}

/// Accumulated findings of one run.
#[derive(Default)]
struct Report {
    violations: Vec<String>,
    files: usize,
    /// Unique `(file, target layer)` pairs. Counting per occurrence would make the number depend
    /// on how often a layer is mentioned instead of on how many dependencies exist.
    edges: BTreeSet<(String, String)>,
    /// Spec §3.1 entries marked `[planned]` that were skipped by the conformance check.
    planned_spec_paths: usize,
}

impl Report {
    fn fail(&mut self, message: String) {
        self.violations.push(message);
    }
}

/// Runs every check against `root` and returns the observable outcome.
///
/// `root` is the repository root: the directory holding the workspace `Cargo.toml`.
/// Every product crate (the root package, then every crate under `crates/`) is checked;
/// `report.files` and the finding order stay stable because the crates and their files are
/// visited in sorted order.
/// The function performs no process-wide side effects and is safe to call from tests.
pub fn run(root: &Path) -> Outcome {
    let crates = match product_crates(root) {
        Ok(crates) => crates,
        Err(message) => {
            return Outcome {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("{message}\n"),
            };
        }
    };
    if crates.is_empty() {
        return Outcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: "no product crate found: the root declares no [package] and crates/ holds no \
                     directory with a Cargo.toml\n"
                .to_string(),
        };
    }

    let root_manifest = root.join("Cargo.toml");
    let phase = match declared_phase(&root_manifest) {
        Ok(phase) => phase,
        Err(message) => {
            return Outcome {
                exit_code: 1,
                stdout: String::new(),
                stderr: message,
            };
        }
    };
    let scope = phase_scope(phase).expect("declared_phase only returns defined phases");
    let workspace_dependencies = workspace_dependency_table(&root_manifest);

    let mut report = Report::default();

    for product in &crates {
        if !product.src.is_dir() {
            return Outcome {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("source directory not found: {}\n", rel(root, &product.src)),
            };
        }

        let manifest_rel = rel(root, &product.manifest);
        WORKSPACE_DEPENDENCIES
            .with(|cell| *cell.borrow_mut() = Some(workspace_dependencies.clone()));
        let declared_deps = match manifest_dependencies(&product.manifest, &manifest_rel) {
            Ok(value) => value,
            Err(message) => {
                return Outcome {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: message,
                };
            }
        };
        WORKSPACE_DEPENDENCIES.with(|cell| *cell.borrow_mut() = None);
        // The Supervisor's own manifest is judged by R1 alone: its allow-list is a strict subset
        // of the phase row, so the phase check could only repeat every finding under another id.
        if product.name != SUPERVISOR_CRATE {
            check_phase_dependencies(&mut report, &manifest_rel, scope, &declared_deps);
        }
        check_supervisor_isolation(&mut report, &manifest_rel, &product.name, &declared_deps);

        let mut declared = DeclaredDependencies::default();
        for dep in &declared_deps {
            declared.insert(&dep.name);
            declared.insert(&dep.alias);
        }

        for path in rust_files(&product.src) {
            report.files += 1;
            let text = match std::fs::read_to_string(&path) {
                Ok(text) => text,
                Err(error) => {
                    return Outcome {
                        exit_code: 1,
                        stdout: String::new(),
                        stderr: format!("cannot read {}: {error}\n", rel(root, &path)),
                    };
                }
            };
            let code = strip_non_code(&text);
            check_milestone_identifiers(&mut report, root, &path, &code);
            check_layer_direction(&mut report, root, &product.src, &path, &code, &product.name);
            check_contracts_purity(
                &mut report,
                root,
                &product.src,
                &path,
                &code,
                &declared,
                &product.name,
            );
        }
    }

    check_workspace_manifest(&mut report, &root_manifest);

    let conformance = spec_conformance::check(root);
    for violation in conformance.violations {
        report.fail(violation);
    }
    report.planned_spec_paths = conformance.planned_skipped;

    render(&report, phase)
}

fn render(report: &Report, phase: u32) -> Outcome {
    if report.violations.is_empty() {
        let mut stdout = String::new();
        let _ = writeln!(
            stdout,
            "architecture check passed: {} source files, {} layer dependency edges; \
             contracts/ purity and Phase {phase} dependency scope match the spec",
            report.files,
            report.edges.len()
        );
        if report.planned_spec_paths > 0 {
            let _ = writeln!(
                stdout,
                "{} planned spec §3.1 path(s) skipped",
                report.planned_spec_paths
            );
        }
        return Outcome {
            exit_code: 0,
            stdout,
            stderr: String::new(),
        };
    }

    let mut stderr = String::new();
    let _ = writeln!(
        stderr,
        "architecture check failed: {} violation(s)\n",
        report.violations.len()
    );
    for violation in &report.violations {
        let _ = writeln!(stderr, "  - {violation}");
    }
    Outcome {
        exit_code: 1,
        stdout: String::new(),
        stderr,
    }
}

/// Every `.rs` file under `src`, sorted so the finding order is stable.
fn rust_files(src: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![src.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                files.push(path);
            }
        }
    }
    files.sort_by(|a, b| a.to_string_lossy().cmp(&b.to_string_lossy()));
    files
}

/// Repository-relative path using `/` separators, so output is platform independent.
fn rel(root: &Path, path: &Path) -> String {
    let stripped = path.strip_prefix(root).unwrap_or(path);
    stripped
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

fn layer_of(src: &Path, path: &Path) -> String {
    module_path(src, path).first().cloned().unwrap_or_default()
}

/// Module path of a file, e.g. `src/domain/task_fsm.rs` → `["domain", "task_fsm"]`.
///
/// `lib.rs`, `main.rs` and `mod.rs` name their directory, so their path does not add a segment.
fn module_path(src: &Path, path: &Path) -> Vec<String> {
    let Ok(stripped) = path.strip_prefix(src) else {
        return Vec::new();
    };
    let parts: Vec<String> = stripped
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect();
    let Some((file_name, dirs)) = parts.split_last() else {
        return Vec::new();
    };
    let mut module: Vec<String> = dirs.to_vec();
    let stem = file_name.strip_suffix(".rs").unwrap_or(file_name);
    if stem != "mod" && stem != "lib" && stem != "main" {
        module.push(stem.to_string());
    }
    module
}

fn allowed_targets(layer: &str, path: &Path) -> Option<&'static [&'static str]> {
    let (_, targets) = LAYER_DEPS.iter().find(|(name, _)| *name == layer)?;
    if layer == BOOTSTRAP_LAYER && !is_composition_root(path) {
        return Some(BOOTSTRAP_WITHOUT_ADAPTERS);
    }
    Some(targets)
}

fn is_composition_root(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.to_string_lossy() == COMPOSITION_ROOT_FILE)
}

fn is_registered_layer(layer: &str) -> bool {
    LAYER_DEPS.iter().any(|(name, _)| *name == layer)
}

fn hint_of(layer: &str) -> &'static str {
    LAYER_HINT
        .iter()
        .find(|(name, _)| *name == layer)
        .map(|(_, hint)| *hint)
        .unwrap_or("")
}

pub(crate) fn line_of(text: &str, offset: usize) -> usize {
    text.as_bytes()[..offset]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count()
        + 1
}

/// Advances `index` by one character, masking it while keeping newlines.
///
/// A multi-byte character is replaced by as many spaces as it has bytes, so the masked text keeps
/// the byte length and every byte offset of the original. Callers rely on that to map a match
/// found in raw source onto the masked code.
fn mask_char(text: &str, index: usize, out: &mut String) -> usize {
    let ch = text[index..].chars().next().expect("index inside text");
    mask(ch, out);
    index + ch.len_utf8()
}

fn mask_slice(slice: &str, out: &mut String) {
    for ch in slice.chars() {
        mask(ch, out);
    }
}

/// Writes `ch` as itself when it is a newline, or as `ch.len_utf8()` spaces otherwise.
fn mask(ch: char, out: &mut String) {
    if ch == '\n' {
        out.push('\n');
    } else {
        out.extend(std::iter::repeat_n(' ', ch.len_utf8()));
    }
}

/// Index just past the literal that starts at `start`, or `None` when no literal starts there.
///
/// Covers cooked strings (`"…"`), raw strings with any number of `#` (`r##"…"##`), their `b` /
/// `c` prefixed forms, and char literals. A single quote that opens a lifetime (`'a`) is not a
/// literal and is left in the code.
fn literal_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if start >= bytes.len() {
        return None;
    }
    if start > 0 {
        let previous = bytes[start - 1];
        if previous == b'_' || previous.is_ascii_alphanumeric() {
            return None;
        }
    }

    let mut index = start;
    if matches!(bytes[index], b'b' | b'c')
        && index + 1 < bytes.len()
        && matches!(bytes[index + 1], b'"' | b'r' | b'\'')
    {
        index += 1;
    }

    if bytes[index] == b'r' {
        let mut probe = index + 1;
        let mut hashes = 0usize;
        while probe < bytes.len() && bytes[probe] == b'#' {
            hashes += 1;
            probe += 1;
        }
        if probe >= bytes.len() || bytes[probe] != b'"' {
            return None;
        }
        let content = probe + 1;
        let closing = format!("\"{}", "#".repeat(hashes));
        return Some(match text[content..].find(&closing) {
            Some(offset) => content + offset + closing.len(),
            None => text.len(),
        });
    }

    if bytes[index] == b'"' {
        let mut probe = index + 1;
        while probe < bytes.len() {
            match bytes[probe] {
                b'\\' => probe += 2,
                b'"' => return Some(probe + 1),
                _ => probe += 1,
            }
        }
        return Some(text.len());
    }

    if bytes[index] == b'\'' {
        return char_literal_end(bytes, index);
    }

    None
}

/// End of a char literal, or `None` when the quote opens a lifetime.
///
/// A literal is either `'\<escape>'`, `'\''` or `'<one char>'`; anything else (`'a`, `'static`)
/// is a lifetime and stays in the scanned code.
fn char_literal_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut probe = start + 1;
    if probe >= bytes.len() {
        return None;
    }

    if bytes[probe] == b'\\' {
        probe += 1;
        if probe >= bytes.len() {
            return None;
        }
        probe += char_len(bytes, probe);
        while probe < bytes.len() && bytes[probe] != b'\'' {
            probe += char_len(bytes, probe);
        }
        return (probe < bytes.len()).then_some(probe + 1);
    }

    probe += char_len(bytes, probe);
    if probe < bytes.len() && bytes[probe] == b'\'' {
        return Some(probe + 1);
    }
    None
}

fn char_len(bytes: &[u8], index: usize) -> usize {
    let byte = bytes[index];
    if byte < 0x80 {
        1
    } else if byte >> 5 == 0b110 {
        2
    } else if byte >> 4 == 0b1110 {
        3
    } else {
        4
    }
}

/// Removes comments and literals in one pass, keeping newlines so line numbers stay valid.
///
/// A single pass is what makes the result trustworthy: a `//` inside a string is part of the
/// string, a `/*` inside a string does not open a comment, and a comment marker cannot swallow
/// code that follows a string on the same line. Block comments nest, as they do in Rust.
pub(crate) fn strip_non_code(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0usize;

    while index < bytes.len() {
        if bytes[index..].starts_with(b"//") {
            while index < bytes.len() && bytes[index] != b'\n' {
                index = mask_char(text, index, &mut out);
            }
            continue;
        }

        if bytes[index..].starts_with(b"/*") {
            let mut depth = 0usize;
            while index < bytes.len() {
                if bytes[index..].starts_with(b"/*") {
                    depth += 1;
                    out.push_str("  ");
                    index += 2;
                } else if bytes[index..].starts_with(b"*/") {
                    depth -= 1;
                    out.push_str("  ");
                    index += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    index = mask_char(text, index, &mut out);
                }
            }
            continue;
        }

        if let Some(end) = literal_end(text, index) {
            mask_slice(&text[index..end], &mut out);
            index = end;
            continue;
        }

        let ch = text[index..].chars().next().expect("index inside text");
        out.push(ch);
        index += ch.len_utf8();
    }

    out
}

/// Byte spans of every literal in `text`, skipping line and nested block comments.
///
/// Character literals are included in the spans; callers that only care about strings can
/// inspect the literal text. Positions are byte offsets into `text`, so a caller can recover
/// line numbers with [`line_of`].
pub(crate) fn literal_spans(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut index = 0usize;

    while index < bytes.len() {
        if bytes[index..].starts_with(b"//") {
            while index < bytes.len() && bytes[index] != b'\n' {
                index += char_len(bytes, index);
            }
            continue;
        }
        if bytes[index..].starts_with(b"/*") {
            let mut depth = 0usize;
            while index < bytes.len() {
                if bytes[index..].starts_with(b"/*") {
                    depth += 1;
                    index += 2;
                } else if bytes[index..].starts_with(b"*/") {
                    depth -= 1;
                    index += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    index += char_len(bytes, index);
                }
            }
            continue;
        }
        if let Some(end) = literal_end(text, index) {
            spans.push((index, end));
            index = end;
            continue;
        }
        index += char_len(bytes, index);
    }

    spans
}

/// Reads one identifier at `position`, returning it and the index just past it.
///
/// A raw identifier is read as the name it spells: `r#adapters` yields `adapters`. Rust accepts
/// both spellings, so a checker that knows only the plain one has a free bypass.
///
/// The name is read as chars, not bytes: `mod λόγος { … }` is a module like any other, and an
/// ASCII-only rule would leave it out of the module path.
fn parse_ident(code: &str, position: usize) -> Option<(String, usize)> {
    let start = if code.get(position..position + 2) == Some("r#") {
        position + 2
    } else {
        position
    };
    let mut chars = code.get(start..)?.char_indices();
    let (_, first) = chars.next()?;
    if !is_ident_start_char(first) {
        return None;
    }
    let mut end = start + first.len_utf8();
    for (offset, ch) in chars {
        if !is_ident_continue_char(ch) {
            break;
        }
        end = start + offset + ch.len_utf8();
    }
    Some((code[start..end].to_string(), end))
}

/// Whether `ch` may start an identifier.
///
/// `is_alphabetic` is not exactly the Unicode `XID_Start` table Rust uses, but it is the right
/// side of the line to err on: a name this accepts but Rust rejects cannot appear in compiled code,
/// while a name this rejects would silently drop a module level and invent a dependency.
fn is_ident_start_char(ch: char) -> bool {
    ch == '_' || ch.is_alphabetic()
}

fn is_ident_continue_char(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric()
}

/// Whether `position` starts a token, i.e. the character before it cannot continue an identifier.
fn ident_start_at(code: &str, position: usize) -> bool {
    match code
        .get(..position)
        .and_then(|prefix| prefix.chars().next_back())
    {
        Some(previous) => !is_ident_continue_char(previous),
        None => true,
    }
}

/// Index of the `}` matching the `{` at `open`, or `None` when the group is unclosed.
///
/// `code` is comment- and literal-free, so braces inside a string cannot disturb the depth.
fn matching_brace(code: &str, open: usize) -> Option<usize> {
    let bytes = code.as_bytes();
    let mut depth = 0usize;
    for (index, byte) in bytes.iter().enumerate().skip(open) {
        match byte {
            b'{' => depth += 1,
            b'}' => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

/// One `::`-separated path alternative.
///
/// `glob` records a trailing `*`. A bare glob has no segments, so the caller must decide whether
/// it names the crate root, the current module or a parent module. A glob after a named segment
/// keeps that segment; the leading layer is still the first one.
#[derive(Debug, Eq, PartialEq)]
struct PathChain {
    segments: Vec<String>,
    glob: bool,
}

/// Every `::`-separated segment chain starting at `position`.
///
/// Brace groups multiply the alternatives: `::adapters::{storage, mcp}` yields
/// `[["adapters", "storage"], ["adapters", "mcp"]]`, and `::{adapters::storage, contracts::Track}`
/// yields `[["adapters", "storage"], ["contracts", "Track"]]`. Groups nest. A trailing alias is
/// ignored because it does not change the leading layer; a trailing glob is kept so a bare `*`
/// can be resolved by the caller instead of vanishing.
fn parse_paths(code: &str, position: usize) -> Vec<PathChain> {
    let bytes = code.as_bytes();
    let cursor = skip_whitespace(bytes, position);
    if code.get(cursor..cursor + 2) != Some("::") {
        return Vec::new();
    }
    parse_chain(code, skip_whitespace(bytes, cursor + 2))
}

/// Parses one or more chains beginning at `position` with either an identifier or a brace group.
fn parse_chain(code: &str, position: usize) -> Vec<PathChain> {
    let bytes = code.as_bytes();
    let cursor = skip_whitespace(bytes, position);

    if bytes.get(cursor) == Some(&b'{') {
        return parse_group(code, cursor);
    }
    if bytes.get(cursor) == Some(&b'*') {
        return vec![PathChain {
            segments: Vec::new(),
            glob: true,
        }];
    }
    let Some((segment, end)) = parse_ident(code, cursor) else {
        return Vec::new();
    };

    let probe = skip_whitespace(bytes, end);
    if code.get(probe..probe + 2) != Some("::") {
        return vec![PathChain {
            segments: vec![segment],
            glob: false,
        }];
    }

    let tails = parse_chain(code, probe + 2);
    if tails.is_empty() {
        return vec![PathChain {
            segments: vec![segment],
            glob: false,
        }];
    }
    tails
        .into_iter()
        .map(|mut tail| {
            let mut segments = Vec::with_capacity(tail.segments.len() + 1);
            segments.push(segment.clone());
            segments.append(&mut tail.segments);
            PathChain {
                segments,
                glob: tail.glob,
            }
        })
        .collect()
}

/// Expands a `{ item, item, ... }` group whose opening brace is at `open`.
fn parse_group(code: &str, open: usize) -> Vec<PathChain> {
    let Some(close) = matching_brace(code, open) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for item in split_top_level(&code[open + 1..close]) {
        paths.extend(parse_chain(&item, 0));
    }
    paths
}

/// One inline `mod name { … }` block: the byte range of its body and the level it adds.
struct InlineMod {
    /// Index of the first byte inside the braces.
    start: usize,
    /// Index of the closing brace, or the end of the text when it is missing.
    end: usize,
    name: String,
}

/// Every inline `mod name { … }` block in `code`, in source order.
///
/// `super` is counted from where it is written, so a block's name belongs to the module path of
/// everything inside it. A declaration without a body (`mod name;`) adds no level here: its
/// contents live in a different file, which is resolved from its own path.
///
/// Comments and literals are already blanked out, so a brace inside them cannot disturb the depth
/// count. `macro_trees` covers the other way a `mod` token can appear without being a module at
/// this position: a token tree is skipped whole, because it is only a module where it is expanded.
fn inline_modules(code: &str, macro_trees: &[(usize, usize)]) -> Vec<InlineMod> {
    let bytes = code.as_bytes();
    let mut blocks: Vec<InlineMod> = Vec::new();
    // Index into `blocks` plus the brace depth of the body that opened it.
    let mut open: Vec<(usize, usize)> = Vec::new();
    let mut pending: Option<String> = None;
    let mut depth = 0usize;
    let mut index = 0usize;
    let mut tree = 0usize;

    while index < bytes.len() {
        if let Some(&(start, end)) = macro_trees.get(tree)
            && index >= start
            && index < end
        {
            index = end;
            tree += 1;
            continue;
        }

        match bytes[index] {
            b'{' => {
                depth += 1;
                if let Some(name) = pending.take() {
                    blocks.push(InlineMod {
                        start: index + 1,
                        end: code.len(),
                        name,
                    });
                    open.push((blocks.len() - 1, depth));
                }
                index += 1;
            }
            b'}' => {
                if open
                    .last()
                    .is_some_and(|(_, open_depth)| *open_depth == depth)
                {
                    let (block, _) = open.pop().expect("checked by is_some_and");
                    blocks[block].end = index;
                }
                depth = depth.saturating_sub(1);
                index += 1;
            }
            _ => match parse_mod_head(code, index) {
                Some((name, body)) => {
                    pending = Some(name);
                    index = body;
                }
                None => index += char_len(bytes, index),
            },
        }
    }

    blocks
}

/// Byte ranges of the token trees that a macro takes as input.
///
/// Both sides are covered: a `macro_rules! name { … }` definition and a `name! { … }` /
/// `name!( … )` / `name![ … ]` invocation. What is inside such a range is not parsed Rust at this
/// position — it becomes code only where the macro is expanded — so treating a `mod` or a `super`
/// there as if it belonged to this file is wrong in both directions: it invents modules that are
/// declared elsewhere and resolves paths against a module path the expansion site decides.
///
/// A `macro_rules!` body is a token tree like any other, so one rule covers both: an identifier
/// followed by `!` followed by a delimiter. `a != b` does not qualify, because `=` is not a
/// delimiter, and `#![…]` does not, because no identifier precedes the `!`.
fn macro_trees(code: &str) -> Vec<(usize, usize)> {
    let bytes = code.as_bytes();
    let mut ranges = Vec::new();
    let mut index = 0usize;

    while index < bytes.len() {
        if !ident_start_at(code, index) {
            index += char_len(bytes, index);
            continue;
        }
        let Some((name, after_name)) = parse_ident(code, index) else {
            index += char_len(bytes, index);
            continue;
        };

        let mut cursor = skip_whitespace(bytes, after_name);
        if bytes.get(cursor) != Some(&b'!') {
            index = after_name;
            continue;
        }
        cursor = skip_whitespace(bytes, cursor + 1);
        // `macro_rules! name { … }` names the macro before its body.
        if name == "macro_rules"
            && let Some((_, after_macro_name)) = parse_ident(code, cursor)
        {
            cursor = skip_whitespace(bytes, after_macro_name);
        }
        if !matches!(bytes.get(cursor), Some(b'{') | Some(b'(') | Some(b'[')) {
            index = after_name;
            continue;
        }

        let Some(end) = matching_delimiter(code, cursor) else {
            // Unbalanced input: the rest cannot be judged by position, so treat it as macro input.
            ranges.push((cursor, code.len()));
            break;
        };
        ranges.push((cursor, end));
        index = end;
    }

    ranges
}

/// Index just past the delimiter pair that opens at `open`, or `None` when it never closes.
///
/// Delimiter kinds are counted together rather than matched pairwise: the goal is to find the end
/// of a balanced token tree, and any mismatch that survives this count is not valid Rust either
/// way.
fn matching_delimiter(code: &str, open: usize) -> Option<usize> {
    let bytes = code.as_bytes();
    if !matches!(bytes.get(open), Some(b'{') | Some(b'(') | Some(b'[')) {
        return None;
    }
    let mut depth = 0usize;
    let mut index = open;
    while index < bytes.len() {
        match bytes[index] {
            b'{' | b'(' | b'[' => depth += 1,
            b'}' | b')' | b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            _ => {}
        }
        index += char_len(bytes, index);
    }
    None
}

/// Whether `offset` lies inside one of the macro token trees, i.e. is not code at this position.
fn inside_macro(macro_trees: &[(usize, usize)], offset: usize) -> bool {
    macro_trees
        .iter()
        .any(|&(start, end)| start <= offset && offset < end)
}

/// The name of an inline module whose header starts at `position`, plus the index of its `{`.
///
/// `None` when `position` is not the start of a `mod name {` header, which is the common case.
fn parse_mod_head(code: &str, position: usize) -> Option<(String, usize)> {
    let bytes = code.as_bytes();
    // `r#mod` is an identifier spelled `mod`, not the keyword: the name starts two bytes earlier.
    if position >= 2 && bytes[position - 2] == b'r' && bytes[position - 1] == b'#' {
        return None;
    }
    // Left boundary: `smod` / `my_mod` are identifiers, not the keyword.
    if !ident_start_at(code, position) {
        return None;
    }
    if code.get(position..position + 3) != Some("mod") {
        return None;
    }
    // Right boundary: `module` / `mod_` continue the identifier, and so would `modλ`.
    let after = position + 3;
    if code
        .get(after..)
        .and_then(|rest| rest.chars().next())
        .is_some_and(is_ident_continue_char)
    {
        return None;
    }

    let mut cursor = skip_whitespace(bytes, after);
    let (name, end) = parse_ident(code, cursor)?;
    cursor = skip_whitespace(bytes, end);
    (bytes.get(cursor) == Some(&b'{')).then_some((name, cursor))
}

fn skip_whitespace(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    index
}

/// Module path in effect at `offset`: the file's own path plus every inline block containing it.
///
/// Blocks are collected when their `{` is reached, so source order is also nesting order and the
/// names append from the outermost inwards.
fn module_at(base: &[String], inline: &[InlineMod], offset: usize) -> Vec<String> {
    let mut module = base.to_vec();
    for block in inline {
        if block.start <= offset && offset < block.end {
            module.push(block.name.clone());
        }
    }
    module
}

/// Every layer reference in `code`, with `self` and `super` resolved against `module`.
///
/// `module` is the path of the file; `inline` holds the `mod name { … }` blocks inside it, so a
/// relative path is counted from the block it is written in rather than from the file. A `super`
/// chain that pops past the crate root cannot compile, and is skipped rather than treated as the
/// root. `self` and `super` inside a macro token tree are unjudged because the expansion site
/// decides their module; `crate` / own-name paths stay judgeable because the expansion cannot
/// change their meaning.
///
/// `path_root_re` is built per crate because the crate's own name starts a crate-relative path
/// just like `crate` does. Brace-grouped paths are expanded into one reference per item, so a
/// dependency hidden inside `crate::{adapters::…}` is judged exactly like `crate::adapters::…`.
/// A bare glob (`crate::*`, `self::*`, `super::*`, or a `{*}` group) has no first segment. It is
/// expanded to the module it globs: the crate root yields every registered product layer, a
/// layer's own module yields that layer, and an inline module under the crate root stays in the
/// root layer.
fn layer_references(
    code: &str,
    module: &[String],
    inline: &[InlineMod],
    macro_trees: &[(usize, usize)],
    path_root_re: &Regex,
    own_name: &str,
    aliases: &[RootAlias],
) -> Vec<LayerReference> {
    let mut references = Vec::new();

    for mat in path_root_re.find_iter(code) {
        let keyword = mat.as_str();
        // A group can mention the same layer twice (`adapters::{storage, mcp}`). One reference
        // per layer keeps the finding list as short as the oracle's set of referenced layers.
        let mut seen = BTreeSet::new();
        for chain in parse_paths(code, mat.end()) {
            let PathChain { segments, glob } = chain;
            let (base, rest) = match keyword {
                "crate" => (Vec::new(), segments.as_slice()),
                name if name == own_name => (Vec::new(), segments.as_slice()),
                "self" => {
                    // A macro expands somewhere else, so `self` there is not this module.
                    if inside_macro(macro_trees, mat.start()) {
                        continue;
                    }
                    (module_at(module, inline, mat.start()), segments.as_slice())
                }
                "super" => {
                    // Where a macro is expanded decides what `super` means, and expansion is not part
                    // of this text. Guessing the definition site is wrong in both directions, so the
                    // chain is left unjudged instead of being reported from the wrong module.
                    if inside_macro(macro_trees, mat.start()) {
                        continue;
                    }
                    let module = module_at(module, inline, mat.start());
                    // The keyword itself pops one level, and every `super` segment pops one more.
                    let pops = 1 + segments
                        .iter()
                        .take_while(|part| part.as_str() == "super")
                        .count();
                    if pops > module.len() {
                        continue;
                    }
                    (
                        module[..module.len() - pops].to_vec(),
                        &segments[pops - 1..],
                    )
                }
                _ => {
                    // An alias is a legal spelling of the root it names, so it resolves the same
                    // way. A mention that follows `::` is a segment, not a root: `crate::k::…`
                    // stays a path through `k`, not a path through the alias.
                    if preceded_by_path_separator(code, mat.start()) {
                        continue;
                    }
                    let Some(alias) = aliases.iter().find(|alias| alias.name == keyword) else {
                        continue;
                    };
                    match alias.base {
                        // `crate` is judged inside a macro as well, because expansion does not
                        // change what the crate root means.
                        AliasBase::CrateRoot => (Vec::new(), segments.as_slice()),
                        AliasBase::Module | AliasBase::Parent => {
                            if inside_macro(macro_trees, mat.start()) {
                                continue;
                            }
                            let module = module_at(module, inline, alias.offset);
                            let pops = usize::from(alias.base == AliasBase::Parent);
                            if pops > module.len() {
                                continue;
                            }
                            (module[..module.len() - pops].to_vec(), segments.as_slice())
                        }
                    }
                }
            };

            // A bare glob names the module itself rather than a segment below it. It therefore
            // has no leading layer to resolve; expand it to the layers that module can contain.
            if glob && rest.is_empty() {
                for layer in glob_layers(&base, module.first()) {
                    if seen.insert(layer.clone()) {
                        references.push(LayerReference {
                            offset: mat.start(),
                            layer,
                        });
                    }
                }
                continue;
            }

            let mut resolved = base;
            resolved.extend(rest.iter().cloned());
            let Some(layer) = resolved.first() else {
                continue;
            };
            if !seen.insert(layer.clone()) {
                continue;
            }
            references.push(LayerReference {
                offset: mat.start(),
                layer: layer.clone(),
            });
        }
    }

    references
}

/// Layers a bare glob can reach.
///
/// A glob of the crate root (`crate::*`, `self::*` at `lib.rs` / `main.rs`, `super::*` from a
/// layer root) can import every product layer, so each registered non-root layer is a target.
/// A glob inside a layer's own module stays in that layer. An inline `mod` under the crate root
/// is part of the root layer, so it has no non-root layer to report.
fn glob_layers(base: &[String], file_layer: Option<&String>) -> Vec<String> {
    if base.is_empty() {
        return LAYER_DEPS
            .iter()
            .map(|(name, _)| (*name).to_string())
            .filter(|name| !name.is_empty())
            .collect();
    }
    if file_layer.is_none() {
        return Vec::new();
    }
    vec![base[0].clone()]
}

/// Splits the items of a `use` brace group on top-level commas.
fn split_top_level(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut depth: i32 = 0;
    for ch in text.chars() {
        if ch == '{' || ch == '(' {
            depth += 1;
        } else if ch == '}' || ch == ')' {
            depth -= 1;
        }
        if ch == ',' && depth == 0 {
            parts.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    parts.push(current);
    parts
        .into_iter()
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect()
}

/// First segment of every item in one `use` statement.
///
/// Taking the first segment matters: the root of `use super::models::{TaskId}` is `super`, not
/// `models`; otherwise a sibling module name would be mistaken for an external crate.
fn roots_of_use(use_text: &str) -> BTreeSet<String> {
    let text = use_text.trim();

    if let Some(rest) = text.strip_prefix('{') {
        let inner = match rest.rfind('}') {
            Some(index) => &rest[..index],
            None => rest,
        };
        let mut roots = BTreeSet::new();
        for part in split_top_level(inner) {
            roots.extend(roots_of_use(&part));
        }
        return roots;
    }

    let mut roots = BTreeSet::new();
    if let Some(caps) = IDENT_PREFIX_RE.captures(text) {
        // Group 1 drops an `r#` prefix, so `use r#serde_json::json;` is judged as `serde_json`.
        if let Some(head) = caps.get(1) {
            roots.insert(head.as_str().to_string());
        }
    }
    roots
}

fn check_layer_direction(
    report: &mut Report,
    root: &Path,
    src: &Path,
    path: &Path,
    code: &str,
    own_name: &str,
) {
    let layer = layer_of(src, path);
    let rel_path = rel(root, path);
    let Some(allowed) = allowed_targets(&layer, path) else {
        report.fail(format!(
            "{rel_path}: unknown layer `{layer}`; register it in LAYER_DEPS"
        ));
        return;
    };

    let module = module_path(src, path);
    let macro_trees = macro_trees(code);
    let inline = inline_modules(code, &macro_trees);
    let aliases = root_aliases(code);
    let path_root_re = path_root_regex(own_name, &aliases);
    for reference in layer_references(
        code,
        &module,
        &inline,
        &macro_trees,
        &path_root_re,
        own_name,
        &aliases,
    ) {
        let target = reference.layer;
        // Registered layers are checked even before their directory exists: Phase 0 has only
        // some layers, and skipping on "directory exists" would let a reverse dependency written
        // ahead of time slip through. Names that are neither registered nor a directory are items
        // of the crate root, such as `crate::VERSION`.
        if !is_registered_layer(&target) && !src.join(&target).exists() {
            continue;
        }
        report.edges.insert((rel_path.clone(), target.clone()));
        if allowed.contains(&target.as_str()) {
            continue;
        }

        let from = if layer.is_empty() { "src root" } else { &layer };
        let hint = if layer == BOOTSTRAP_LAYER && target == "adapters" {
            "only bootstrap/composition_root.rs may wire concrete adapters (§3.2 item 6)"
                .to_string()
        } else {
            hint_of(&layer).to_string()
        };
        report.fail(format!(
            "{rel_path}:{}: `{from}` must not depend on `{target}` — {hint}",
            line_of(code, reference.offset)
        ));
    }
}

fn check_contracts_purity(
    report: &mut Report,
    root: &Path,
    src: &Path,
    path: &Path,
    code: &str,
    declared: &DeclaredDependencies,
    own_name: &str,
) {
    let rel_path = rel(root, path);
    // Prefixes are derived from the crate's own source directory, so the rule follows a crate
    // that is not named `octog` instead of silently applying to nothing.
    let src_rel = format!("{}/", rel(root, src));
    let is_contracts = rel_path.starts_with(&format!("{src_rel}contracts/"));
    let storage_prefix = format!("{src_rel}{STORAGE_PREFIX}");

    for (pattern, label) in FORBIDDEN_IN_CONTRACTS.iter() {
        if !is_contracts {
            break;
        }
        for hit in pattern.find_iter(code) {
            report.fail(format!(
                "{rel_path}:{}: contracts/ contains {label} (§4.6 forbids leaking driver types)",
                line_of(code, hit.start())
            ));
        }
    }

    for (pattern, label) in STORAGE_ONLY.iter() {
        for hit in pattern.find_iter(code) {
            if !rel_path.starts_with(&storage_prefix) {
                report.fail(format!(
                    "{rel_path}:{}: {label} may only appear in {STORAGE_PREFIX}/ (§3.2 item 5)",
                    line_of(code, hit.start())
                ));
            }
        }
    }

    if !is_contracts {
        return;
    }

    // One finding per crate name and file. Without this, a crate imported by `use` and also
    // named in an expression would be reported twice for the same violation.
    let mut reported: BTreeMap<String, usize> = BTreeMap::new();

    for caps in USE_RE.captures_iter(code) {
        let Some(statement) = caps.get(0) else {
            continue;
        };
        for root_name in roots_of_use(&caps[1]) {
            if is_allowed_root(&root_name, own_name) {
                continue;
            }
            reported.entry(root_name).or_insert(statement.start());
        }
    }

    // Inline paths such as `serde_json::json!` bypass `use` entirely. Only declared dependencies
    // are considered here: an arbitrary `Foo::new()` in contracts is an in-scope type, not a
    // crate, and reporting those would make the gate unusable.
    for caps in PATH_IDENT_RE.captures_iter(code) {
        let Some(root_name) = caps.get(1) else {
            continue;
        };
        let name = root_name.as_str();
        if is_allowed_root(name, own_name) || !declared.contains(name) {
            continue;
        }
        reported
            .entry(name.to_string())
            .or_insert(root_name.start());
    }

    for (root_name, offset) in reported {
        report.fail(format!(
            "{rel_path}:{}: contracts/ references unauthorized external crate `{root_name}`",
            line_of(code, offset)
        ));
    }
}

fn is_allowed_root(root_name: &str, own_name: &str) -> bool {
    BUILTIN_ROOTS.contains(&root_name)
        || CONTRACTS_ALLOWED_EXTERNAL.contains(&root_name)
        || root_name == own_name
}

/// Which allowlist row judges a dependency (`spec §15.2`).
///
/// The distinction matters because a manifest can declare the same crate name in up to four
/// places, and only the plain `[dependencies]` table used to be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DepKind {
    /// `[dependencies]` or `[target.<spec>.dependencies]`.
    Normal,
    /// `[dev-dependencies]` or `[target.<spec>.dev-dependencies]`.
    Dev,
    /// `[build-dependencies]` or `[target.<spec>.build-dependencies]`.
    Build,
}

impl DepKind {
    /// Label used in diagnostics, matching the table the reader sees.
    fn label(self) -> &'static str {
        match self {
            DepKind::Normal => "dependency",
            DepKind::Dev => "dev-dependency",
            DepKind::Build => "build-dependency",
        }
    }
}

/// One dependency declaration, with the table it came from.
///
/// `target` holds the `[target.<spec>]` key when the table is target-conditional. Declarations of
/// the same crate in different tables remain distinct because a target restriction must reject
/// every broader or differently scoped occurrence.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeclaredDep {
    /// The package the dependency resolves to; manifest rules judge this name.
    name: String,
    /// The key as written in the table: the crate name source code sees (`json` for
    /// `json = { package = "serde_json" }`). Equal to `name` unless the dependency is renamed.
    alias: String,
    kind: DepKind,
    target: Option<String>,
}

/// Parses every dependency table of a crate manifest.
///
/// Covers the four places cargo accepts a dependency: `[dependencies]`, `[dev-dependencies]`,
/// `[build-dependencies]` and each of those under `[target.<spec>]`. Reading only the first two
/// (as an earlier version did) left a target-conditional or build-time crate outside the phase
/// allowlist entirely, so the gate passed without judging it.
///
/// `[workspace.dependencies]` is not a dependency of any crate by itself: declaring a version at
/// the workspace root does not put the crate in a product crate's dependency graph. A product
/// crate that uses it must still list it, which is where this check sees it; an inherited
/// `x.workspace = true` entry is then resolved through [`WORKSPACE_DEPENDENCIES`] so a rename
/// declared at the root (`tokio = { package = "octog" }`) cannot hide the package.
///
/// `rel_path` is used only in diagnostics, so a missing or malformed manifest is reported the way
/// a reader sees the repository instead of with an absolute path.
fn manifest_dependencies(path: &Path, rel_path: &str) -> Result<Vec<DeclaredDep>, String> {
    if !path.is_file() {
        return Err(format!("manifest not found: {rel_path}\n"));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {rel_path}: {error}\n"))?;
    let value: Value =
        toml::from_str(&text).map_err(|error| format!("cannot parse {rel_path}: {error}\n"))?;

    let Some(root_table) = value.as_table() else {
        return Err(format!(
            "cannot parse {rel_path}: the document is not a table\n"
        ));
    };

    let mut found = Vec::new();
    collect_dependencies(
        &mut found,
        root_table,
        "dependencies",
        DepKind::Normal,
        None,
    );
    // Cargo only reads `dev-dependencies`; `dev_dependencies` is the underscore spelling older
    // manifests used and is accepted here so a manifest cannot hide a crate behind it.
    let dev_key = if root_table.get("dev-dependencies").is_some() {
        "dev-dependencies"
    } else {
        "dev_dependencies"
    };
    collect_dependencies(&mut found, root_table, dev_key, DepKind::Dev, None);
    collect_dependencies(
        &mut found,
        root_table,
        "build-dependencies",
        DepKind::Build,
        None,
    );

    if let Some(targets) = root_table.get("target").and_then(Value::as_table) {
        for (spec, entry) in targets {
            let Some(table) = entry.as_table() else {
                continue;
            };
            collect_dependencies(
                &mut found,
                table,
                "dependencies",
                DepKind::Normal,
                Some(spec),
            );
            collect_dependencies(
                &mut found,
                table,
                "dev-dependencies",
                DepKind::Dev,
                Some(spec),
            );
            collect_dependencies(
                &mut found,
                table,
                "build-dependencies",
                DepKind::Build,
                Some(spec),
            );
        }
    }

    // Stable order independent of manifest layout: the corpus compares output byte for byte, and
    // TOML tables do not promise iteration order.
    found.sort_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then(left.alias.cmp(&right.alias))
            .then(left.kind.cmp(&right.kind))
            .then(left.target.cmp(&right.target))
    });
    found.dedup_by(|left, right| {
        left.name == right.name
            && left.alias == right.alias
            && left.kind == right.kind
            && left.target == right.target
    });
    Ok(found)
}

/// The `[workspace.dependencies]` table of the root manifest, or an empty table when absent.
fn workspace_dependency_table(root_manifest: &Path) -> toml::map::Map<String, Value> {
    std::fs::read_to_string(root_manifest)
        .ok()
        .and_then(|text| toml::from_str::<Value>(&text).ok())
        .as_ref()
        .and_then(|root| root.get("workspace"))
        .and_then(|workspace| workspace.get("dependencies"))
        .and_then(Value::as_table)
        .cloned()
        .unwrap_or_default()
}

thread_local! {
    /// `[workspace.dependencies]` of the root manifest, set for the duration of one
    /// [`manifest_dependencies`] parse so `x.workspace = true` entries resolve to their package.
    static WORKSPACE_DEPENDENCIES: std::cell::RefCell<Option<toml::map::Map<String, Value>>> =
        const { std::cell::RefCell::new(None) };
}

/// Appends the entries of one dependency table, if it exists.
fn collect_dependencies(
    out: &mut Vec<DeclaredDep>,
    table: &toml::map::Map<String, Value>,
    key: &str,
    kind: DepKind,
    target: Option<&str>,
) {
    let Some(entries) = table.get(key).and_then(Value::as_table) else {
        return;
    };
    let workspace_deps = WORKSPACE_DEPENDENCIES.with(|cell| cell.borrow().clone());
    for (alias, value) in entries {
        // `core = { package = "octog" }` renames the crate and `core.workspace = true`
        // inherits a rename declared at the workspace root: in both cases the dependency is the
        // package, and judging only the key would let any allow-list be bypassed by a rename.
        let inline = value.as_table();
        let mut package = inline
            .and_then(|table| table.get("package"))
            .and_then(Value::as_str)
            .map(str::to_string);
        if inline
            .and_then(|table| table.get("workspace"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            package = workspace_deps
                .as_ref()
                .and_then(|deps| deps.get(alias))
                .and_then(Value::as_table)
                .and_then(|spec| spec.get("package"))
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        out.push(DeclaredDep {
            name: package.unwrap_or_else(|| alias.clone()),
            alias: alias.clone(),
            kind,
            target: target.map(str::to_string),
        });
    }
}

/// Rules R1–R4 of RFC 0269 §11: the Supervisor's dependency allow-list (R1), its distance from
/// the business Runtime (R2) and from storage drivers / protocol SDKs (R4), and the absence of a
/// reverse dependency from any other product crate (R3).
///
/// The rules match by crate name, so a product crate added later neither gains the Supervisor's
/// exemptions nor escapes R3. A dependency that is forbidden by R2 or R4 is reported once under
/// that rule rather than again under R1: the rule id is what tells a reader which boundary moved.
fn check_supervisor_isolation(
    report: &mut Report,
    rel_path: &str,
    crate_name: &str,
    deps: &[DeclaredDep],
) {
    let normalize = |name: &str| name.replace('-', "_");
    if crate_name != SUPERVISOR_CRATE {
        for dep in deps {
            if normalize(&dep.name) == SUPERVISOR_CRATE {
                report.fail(format!(
                    "{rel_path}: {} `octog-supervisor` violates R3 (RFC 0269 §11): no product \
                     crate other than octog-supervisor may depend on it",
                    dep.kind.label()
                ));
            }
        }
        return;
    }

    for dep in deps {
        let name = normalize(&dep.name);
        let target = match &dep.target {
            Some(spec) => format!(" (target `{spec}`)"),
            None => String::new(),
        };
        let label = dep.kind.label();
        let declared = dep.name.as_str();
        if SUPERVISOR_FORBIDDEN_BUSINESS_DEPS
            .iter()
            .any(|forbidden| normalize(forbidden) == name)
        {
            report.fail(format!(
                "{rel_path}: {label} `{declared}`{target} violates R2 (RFC 0269 §11): \
                 octog-supervisor must not depend on the business Runtime"
            ));
            continue;
        }
        if SUPERVISOR_FORBIDDEN_STORAGE_AND_SDK_DEPS
            .iter()
            .any(|forbidden| normalize(forbidden) == name)
        {
            report.fail(format!(
                "{rel_path}: {label} `{declared}`{target} violates R4 (RFC 0269 §11): \
                 octog-supervisor must not depend on storage drivers or protocol SDKs"
            ));
            continue;
        }
        let allowed = match dep.kind {
            // A build script is compiled with the crate, so it gets no wider set than the crate.
            DepKind::Normal | DepKind::Build => SUPERVISOR_ALLOWED_DEPS,
            DepKind::Dev => SUPERVISOR_ALLOWED_DEV_DEPS,
        };
        if !allowed.iter().any(|allowed| normalize(allowed) == name) {
            report.fail(format!(
                "{rel_path}: {label} `{declared}`{target} violates R1 (RFC 0269 §11): outside \
                 the octog-supervisor dependency allow-list"
            ));
        }
    }
}

/// Returns the allowlist for `phase`, or `None` when the delivery plan has no such phase.
fn phase_scope(phase: u32) -> Option<&'static PhaseScope> {
    PHASE_SCOPES.iter().find(|scope| scope.phase == phase)
}

fn phase_target_scope(phase: u32) -> Option<&'static PhaseTargetScope> {
    PHASE_TARGET_SCOPES
        .iter()
        .filter(|scope| scope.phase <= phase)
        .max_by_key(|scope| scope.phase)
}

/// Reads the phase the repository declares, defaulting to [`DEFAULT_PHASE`].
///
/// Only the phase key is judged here. A missing, unreadable or unparsable root manifest is left to
/// [`check_workspace_manifest`], which already reports it, so the two checks never disagree about
/// the same file or emit two messages for one defect.
fn declared_phase(root_manifest: &Path) -> Result<u32, String> {
    if !root_manifest.is_file() {
        return Ok(DEFAULT_PHASE);
    }
    let Ok(text) = std::fs::read_to_string(root_manifest) else {
        return Ok(DEFAULT_PHASE);
    };
    let Ok(value) = toml::from_str::<Value>(&text) else {
        return Ok(DEFAULT_PHASE);
    };

    let Some(declared) = value
        .get("workspace")
        .and_then(|workspace| workspace.get("metadata"))
        .and_then(|metadata| metadata.get("octog"))
        .and_then(|octog| octog.get("phase"))
    else {
        return Ok(DEFAULT_PHASE);
    };

    let Some(raw) = declared.as_integer() else {
        return Err(format!(
            "workspace.metadata.octog.phase must be an integer, found {declared}\n"
        ));
    };
    let Ok(phase) = u32::try_from(raw) else {
        return Err(format!(
            "workspace.metadata.octog.phase {raw} is not a phase of docs/PROJECT_SPEC.md §16\n"
        ));
    };
    if phase_scope(phase).is_none() {
        let defined: Vec<String> = PHASE_SCOPES.iter().map(|s| s.phase.to_string()).collect();
        return Err(format!(
            "workspace.metadata.octog.phase {phase} is not a phase of docs/PROJECT_SPEC.md §16; \
             expected one of {}\n",
            defined.join(", ")
        ));
    }
    Ok(phase)
}

/// Rejects any declared dependency the current phase does not allow.
///
/// `build-dependencies` are judged against the runtime allowlist: a build script is still compiled
/// with the crate, so the phase that may introduce it is the same one. Target-conditional tables
/// are judged the same way and named in the diagnostic, because a violation that only appears on
/// one platform is otherwise hard to locate.
fn check_phase_dependencies(
    report: &mut Report,
    rel_path: &str,
    scope: &PhaseScope,
    deps: &[DeclaredDep],
) {
    let target_scope = phase_target_scope(scope.phase);
    for dep in deps {
        // A dependency on the Supervisor is reported by R3 (RFC 0269 §11), which names the edge.
        if dep.name.replace('-', "_") == SUPERVISOR_CRATE {
            continue;
        }
        let target = match &dep.target {
            Some(spec) => format!(" (target `{spec}`)"),
            None => String::new(),
        };
        if target_scope
            .is_some_and(|scope| scope.windows_only_deps.iter().any(|name| *name == dep.name))
            && (dep.kind != DepKind::Normal || dep.target.as_deref() != Some("cfg(windows)"))
        {
            report.fail(format!(
                "{rel_path}: {label} `{name}`{target} must be declared only in \
                 [target.'cfg(windows)'.dependencies] for Phase {phase} (§16)",
                label = dep.kind.label(),
                name = dep.name,
                phase = scope.phase,
            ));
            continue;
        }
        let allowed = match dep.kind {
            DepKind::Normal | DepKind::Build => scope.deps,
            DepKind::Dev => scope.dev_deps,
        };
        if allowed.iter().any(|name| *name == dep.name) {
            continue;
        }
        report.fail(format!(
            "{rel_path}: {label} `{name}`{target} is outside the Phase {phase} allowlist (§16)",
            label = dep.kind.label(),
            name = dep.name,
            phase = scope.phase,
        ));
    }
}

/// A declared item whose identifier starts with a roadmap milestone: `Phase23…` or `P23C…`.
///
/// The `P` form requires the digit run to be followed by an upper-case letter or underscore so
/// that ordinary identifiers such as `P2pSocket` or `PascalCase` are left alone; a slice id
/// written as `P23c…` is not matched and must be caught in review.
static MILESTONE_IDENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(?:struct|enum|trait|type|fn|const|static)\s+(?:r#)?((?:Phase\d+|P\d+[A-Z_])[A-Za-z0-9_]*)",
    )
    .expect("MILESTONE_IDENT_RE is a valid pattern")
});

/// Denies roadmap milestones in product-crate item names.
///
/// A phase number is the coordinate of the change that introduced a type, not part of its
/// long-lived role, and it stops being true once the phase closes. Doc comments, string
/// literals and `tools/` (not a product crate) are outside the check; `strip_non_code` has
/// already blanked the first two before this runs.
fn check_milestone_identifiers(report: &mut Report, root: &Path, path: &Path, code: &str) {
    for captures in MILESTONE_IDENT_RE.captures_iter(code) {
        let name = &captures[1];
        let offset = captures.get(1).map_or(0, |m| m.start());
        let line = code[..offset].bytes().filter(|b| *b == b'\n').count() + 1;
        report.fail(format!(
            "{}:{line}: identifier `{name}` is named after a roadmap phase; item names carry the \
             role, the phase belongs in the doc comment",
            rel(root, path)
        ));
    }
}

fn check_workspace_manifest(report: &mut Report, root_manifest: &Path) {
    if !root_manifest.is_file() {
        report.fail("root Cargo.toml is missing".to_string());
        return;
    }
    let Ok(text) = std::fs::read_to_string(root_manifest) else {
        report.fail("root Cargo.toml cannot be read".to_string());
        return;
    };
    let Ok(value) = toml::from_str::<Value>(&text) else {
        report.fail("root Cargo.toml is not valid TOML".to_string());
        return;
    };

    let workspace = value.get("workspace");
    let string_list = |key: &str| -> Vec<String> {
        workspace
            .and_then(|section| section.get(key))
            .and_then(|entry| entry.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };

    let members = string_list("members");

    if members.iter().any(|item| item.contains("reference")) {
        report.fail("reference/ must not appear in workspace members".to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create fixture directory");
        }
        std::fs::write(path, text).expect("write fixture file");
    }

    fn write_minimal_spec(root: &Path) {
        write(
            &root.join("docs/PROJECT_SPEC.md"),
            "# Spec\n\n### 3.1 Cargo Workspace\n\n```text\noctog/\n├── Cargo.toml\n```\n",
        );
    }

    fn minimal_tree(root: &Path) {
        write(
            &root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/octog\"]\nexclude = [\"reference\"]\n",
        );
        write_minimal_spec(root);
        write(
            &root.join("crates/octog/Cargo.toml"),
            "[package]\nname = \"octog\"\n\n[dependencies]\nserde = \"1\"\n",
        );
        write(
            &root.join("crates/octog/src/lib.rs"),
            "pub mod contracts;\n",
        );
        write(
            &root.join("crates/octog/src/contracts/mod.rs"),
            "pub mod models;\n",
        );
    }

    /// Adds a second product crate so the multi-crate behaviour can be exercised.
    fn write_second_crate(root: &Path, domain_source: &str) {
        write(
            &root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/octog\", \"crates/future-crate\"]\nexclude = [\"reference\"]\n",
        );
        write(
            &root.join("crates/future-crate/Cargo.toml"),
            "[package]\nname = \"future-crate\"\n\n[dependencies]\nserde = \"1\"\n",
        );
        write(
            &root.join("crates/future-crate/src/lib.rs"),
            "pub mod domain;\n",
        );
        write(
            &root.join("crates/future-crate/src/domain/mod.rs"),
            domain_source,
        );
    }

    #[test]
    fn clean_tree_passes() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 0, "stderr: {}", outcome.stderr);
        assert!(outcome.stdout.contains("architecture check passed"));
    }

    /// Negative control for the "registered layer, directory absent" rule: the reverse dependency
    /// must be reported even though `adapters/` does not exist in the tree.
    #[test]
    fn absent_but_registered_layer_is_still_checked() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/domain/mod.rs"),
            "use crate::adapters::storage;\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1);
        assert!(
            outcome.stderr.contains("must not depend on `adapters`"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// A brace-grouped path is the same dependency as its flat spelling: expanding the group is
    /// not optional, otherwise `crate::{adapters::…}` is a cheaper way to write a forbidden edge.
    #[test]
    fn brace_grouped_layer_path_is_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/domain/mod.rs"),
            "use crate::{adapters::storage};\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        assert!(
            outcome
                .stderr
                .contains("`domain` must not depend on `adapters`"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// Every item of a group is judged, not just the first. One benign item must not hide a
    /// reverse dependency that shares the group.
    #[test]
    fn every_item_of_brace_group_is_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/domain/mod.rs"),
            "use crate::{contracts::Track, adapters::storage, kernel::Effort};\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        assert!(
            outcome
                .stderr
                .contains("`domain` must not depend on `adapters`"),
            "stderr: {}",
            outcome.stderr
        );
        assert!(
            outcome
                .stderr
                .contains("`domain` must not depend on `kernel`"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// A `super` root that starts inside a brace group resolves exactly like its flat spelling.
    #[test]
    fn brace_grouped_super_chain_is_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/domain/nested/mod.rs"),
            "use super::{super::adapters::storage};\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        assert!(
            outcome
                .stderr
                .contains("`domain` must not depend on `adapters`"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// The parse helper itself: prefix before a group is kept and nested groups are expanded.
    #[test]
    fn parse_paths_expands_nested_brace_groups() {
        let paths = parse_paths("::{contracts::Track, adapters::{storage, mcp}}", 0);
        assert_eq!(
            paths,
            vec![
                PathChain {
                    segments: vec!["contracts".to_string(), "Track".to_string()],
                    glob: false,
                },
                PathChain {
                    segments: vec!["adapters".to_string(), "storage".to_string()],
                    glob: false,
                },
                PathChain {
                    segments: vec!["adapters".to_string(), "mcp".to_string()],
                    glob: false,
                },
            ]
        );
    }

    /// A bare glob must survive parsing: dropping it would silently accept an unanalysable
    /// dependency. A glob after a named segment keeps that segment and therefore its layer.
    #[test]
    fn parse_paths_keeps_bare_and_trailing_globs() {
        assert_eq!(
            parse_paths("::{*}", 0),
            vec![PathChain {
                segments: Vec::new(),
                glob: true,
            }]
        );
        assert_eq!(
            parse_paths("::{adapters::*, contracts}", 0),
            vec![
                PathChain {
                    segments: vec!["adapters".to_string()],
                    glob: true,
                },
                PathChain {
                    segments: vec!["contracts".to_string()],
                    glob: false,
                },
            ]
        );
    }

    /// `self::…` is the module where it is written, not a generic root. From `domain/mod.rs`,
    /// `self::adapters` is `domain::adapters` and must stay inside the `domain` layer.
    #[test]
    fn self_path_in_layer_root_stays_in_layer() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/domain/mod.rs"),
            "use self::adapters::storage;\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 0, "stderr: {}", outcome.stderr);
    }

    /// A macro expands somewhere else, so `self` in its token tree is not this file's module.
    /// Treating it as the definition site would invent a dependency the expanded code may not have.
    #[test]
    fn self_path_inside_macro_is_not_resolved() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/lib.rs"),
            "macro_rules! m {\n    () => {\n        use self::adapters::storage;\n    };\n}\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 0, "stderr: {}", outcome.stderr);
    }

    /// A glob of the current module does not leave the file's layer.
    #[test]
    fn self_glob_in_layer_root_stays_in_layer() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/domain/mod.rs"),
            "use self::*;\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 0, "stderr: {}", outcome.stderr);
    }

    /// A glob of the parent module stays in the parent's layer when that module is not the root.
    #[test]
    fn super_glob_in_nested_module_stays_in_layer() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/domain/nested/mod.rs"),
            "use super::*;\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 0, "stderr: {}", outcome.stderr);
    }

    /// An inline module under `src/lib.rs` belongs to the crate-root layer. A glob of it must not
    /// be mistaken for a top-level layer named after the inline module.
    #[test]
    fn self_glob_inside_inline_root_mod_stays_in_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/lib.rs"),
            "mod adapters {\n    use self::*;\n}\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 0, "stderr: {}", outcome.stderr);
    }

    /// `crate::*` imports every crate-root item, so every registered product layer is a possible
    /// target. A gate that drops the bare glob accepts an unanalysable reverse dependency.
    #[test]
    fn crate_root_glob_covers_every_layer() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/lib.rs"),
            "use crate::*;\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        assert!(
            outcome
                .stderr
                .contains("`src root` must not depend on `domain`"),
            "stderr: {}",
            outcome.stderr
        );
        assert!(
            outcome
                .stderr
                .contains("`src root` must not depend on `adapters`"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// `self::*` at the crate root is the same glob of crate-root items as `crate::*`.
    #[test]
    fn self_glob_from_crate_root_covers_every_layer() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/lib.rs"),
            "use self::*;\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        assert!(
            outcome
                .stderr
                .contains("`src root` must not depend on `adapters`"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// `super::*` from a layer root globs the crate root, so the same all-layer rule applies.
    #[test]
    fn super_glob_from_layer_root_covers_every_layer() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/domain/mod.rs"),
            "use super::*;\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        assert!(
            outcome
                .stderr
                .contains("`domain` must not depend on `adapters`"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// A crate-root glob inside a macro is still judged: expansion cannot change what `crate::`
    /// means. Only relative `self` / `super` paths are unjudged there.
    #[test]
    fn crate_glob_inside_macro_is_still_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/lib.rs"),
            "macro_rules! m {\n    () => {\n        use crate::*;\n    };\n}\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        assert!(
            outcome
                .stderr
                .contains("`src root` must not depend on `adapters`"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// `use crate as k;` makes `k::adapters::…` the same dependency as `crate::adapters::…`.
    /// Without the alias in the root set the path resolves to nothing and a legal spelling
    /// becomes cheaper than the plain one.
    #[test]
    fn crate_alias_is_the_same_dependency() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/domain/mod.rs"),
            "use crate as k;\n\npub use k::adapters::storage::SqliteRepo;\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        assert!(
            outcome
                .stderr
                .contains("`domain` must not depend on `adapters`"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// `extern crate self as k;` is the other spelling of the same rename, and the grouped form
    /// `use crate::{self as k};` is a third.
    #[test]
    fn every_root_alias_spelling_is_the_same_dependency() {
        for declaration in [
            "extern crate self as k;",
            "use crate::{self as k};",
            "pub use crate as k;",
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            minimal_tree(dir.path());
            write(
                &dir.path().join("crates/octog/src/domain/mod.rs"),
                &format!("{declaration}\n\npub use k::adapters::storage::SqliteRepo;\n"),
            );
            let outcome = run(dir.path());
            assert_eq!(
                outcome.exit_code, 1,
                "{declaration}: stderr: {}",
                outcome.stderr
            );
            assert!(
                outcome
                    .stderr
                    .contains("`domain` must not depend on `adapters`"),
                "{declaration}: stderr: {}",
                outcome.stderr
            );
        }
    }

    /// An alias of the crate root carries its globs too: `k::*` reaches every registered layer,
    /// exactly like `crate::*`.
    #[test]
    fn crate_alias_glob_covers_every_layer() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/domain/mod.rs"),
            "use crate as k;\nuse k::*;\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        for layer in ["kernel", "runtime", "adapters"] {
            assert!(
                outcome
                    .stderr
                    .contains(&format!("`domain` must not depend on `{layer}`")),
                "missing {layer}; stderr: {}",
                outcome.stderr
            );
        }
    }

    /// `use super as k;` names the parent module, not the crate root, so `k::adapters` from
    /// `domain/nested/` is `domain::adapters`: a module inside `domain`, not the `adapters` layer.
    /// Reporting it would be a false positive invented by treating every alias as the root.
    #[test]
    fn parent_alias_stays_in_the_layer_it_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/domain/mod.rs"),
            "pub mod nested;\n",
        );
        write(
            &dir.path().join("crates/octog/src/domain/nested/mod.rs"),
            "use super as k;\n\npub use k::adapters::storage::SqliteRepo;\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 0, "stderr: {}", outcome.stderr);
    }

    /// A mention that is a path *segment* is not an alias use: `crate::k::adapters` is a path
    /// through the module `k`, so reading `k` as the root would invent a dependency.
    #[test]
    fn alias_mentioned_as_a_segment_is_not_a_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/domain/mod.rs"),
            "use crate as k;\n\npub use crate::k::adapters::storage::SqliteRepo;\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 0, "stderr: {}", outcome.stderr);
    }

    /// The same dependency written as an expression path instead of a `use` statement. A gate
    /// that only reads `use` statements lets this through.
    #[test]
    fn inline_layer_path_is_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/domain/mod.rs"),
            "pub fn f() {\n    let _ = crate::adapters::storage::SqliteRepo::new();\n}\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1);
        assert!(
            outcome
                .stderr
                .contains("`domain` must not depend on `adapters`"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// `super` chains are resolved against the module path, so `super::super::adapters` from
    /// `domain/nested/mod.rs` is a reference to the crate-root `adapters` layer.
    #[test]
    fn super_chain_resolves_to_layer() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/domain/nested/mod.rs"),
            "use super::super::adapters::storage;\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1);
        assert!(
            outcome
                .stderr
                .contains("`domain` must not depend on `adapters`"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// A chain long enough to reach the crate root is reported even from inside nested inline
    /// blocks. This direction is not what block tracking adds — every `super` token in the chain
    /// is also parsed as its own head, so a chain reaching the root is caught under either reading
    /// — but it must not regress: the deeper path must not make the gate silent.
    #[test]
    fn deep_super_chain_inside_inline_mods_still_reaches_adapters() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/domain/task_fsm.rs"),
            "mod nested {\n    mod deeper {\n        \
             use super::super::super::super::adapters::storage;\n    }\n}\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        assert!(
            outcome.stderr.contains(
                "crates/octog/src/domain/task_fsm.rs:3: `domain` must not depend on \
                 `adapters`"
            ),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// What block tracking actually fixes: `super::super::adapters` written one block in resolves
    /// to `crate::domain::adapters`, which is the layer it is already in. Reading the file path
    /// instead of the block path pops one level too many and invents a dependency on `adapters` —
    /// a false positive that trains reviewers to ignore the gate.
    #[test]
    fn super_inside_inline_mod_is_not_over_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/domain/task_fsm.rs"),
            "mod nested {\n    use super::super::adapters::storage;\n}\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 0, "stderr: {}", outcome.stderr);
    }

    /// A module named with a raw identifier is the same module: `mod r#nested { … }` adds one
    /// level, and the name is read as `nested`. Same shape as the over-report case, so a name that
    /// is not tracked shows up as an invented violation.
    #[test]
    fn raw_identifier_mod_name_adds_one_level() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/domain/task_fsm.rs"),
            "mod r#nested {\n    use super::super::adapters::storage;\n}\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 0, "stderr: {}", outcome.stderr);
    }

    /// `crate::` paths do not depend on the module path at all, so an inline `mod` must not shift
    /// them: the reverse dependency is still reported from inside the block.
    #[test]
    fn crate_path_inside_inline_mod_is_still_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/domain/task_fsm.rs"),
            "mod nested {\n    use crate::adapters::storage;\n}\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
    }

    /// A crate-root file has an empty module path, so under the old reading every `super` chain
    /// was skipped (`pops > module.len()` with `len == 0`). Two inline blocks put the chain back
    /// in reach of `crate::adapters`, which is a reverse dependency from the root layer — a new
    /// detection, not a removed false positive.
    #[test]
    fn crate_root_inline_mod_super_is_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/lib.rs"),
            "pub mod contracts;\n\nmod outer {\n    mod inner {\n        \
             use super::super::adapters::storage;\n    }\n}\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        assert!(
            outcome
                .stderr
                .contains("`src root` must not depend on `adapters`"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// A `mod` inside a macro body is a module where the macro is expanded, not where it is
    /// written. Judging it at the definition site turns a call from a submodule into a dependency
    /// the root layer does not have.
    #[test]
    fn macro_body_mod_is_not_resolved_at_the_definition_site() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/lib.rs"),
            "pub mod contracts;\npub mod domain;\n\nmacro_rules! make {\n    () => {\n        \
             mod nested {\n            use super::super::adapters::storage;\n        }\n    };\n}\n",
        );
        write(
            &dir.path().join("crates/octog/src/domain/mod.rs"),
            "pub mod adapters;\npub mod task_fsm;\n",
        );
        write(
            &dir.path().join("crates/octog/src/domain/adapters.rs"),
            "pub struct Storage;\n",
        );
        write(
            &dir.path().join("crates/octog/src/domain/task_fsm.rs"),
            "make!();\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 0, "stderr: {}", outcome.stderr);
    }

    /// Skipping macro token trees must not silence `crate::` paths inside them: a macro that
    /// names `crate::adapters` depends on `adapters` wherever it is expanded.
    #[test]
    fn crate_path_inside_macro_body_is_still_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/domain/task_fsm.rs"),
            "macro_rules! bad {\n    () => {\n        use crate::adapters::storage;\n    };\n}\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
    }

    /// Rust identifiers are Unicode, so `mod λόγος { … }` adds a level like any other module.
    /// An ASCII-only rule drops it and invents a dependency.
    #[test]
    fn unicode_mod_name_adds_one_level() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/domain/task_fsm.rs"),
            "mod λόγος {\n    use super::super::adapters::storage;\n}\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 0, "stderr: {}", outcome.stderr);
    }

    /// Spec §3.2 item 6: bootstrap may wire adapters only in the composition root.
    #[test]
    fn only_composition_root_may_wire_adapters() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/bootstrap/config.rs"),
            "use crate::adapters::storage::SqliteRepo;\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1);
        assert!(
            outcome
                .stderr
                .contains("only bootstrap/composition_root.rs may wire concrete adapters"),
            "stderr: {}",
            outcome.stderr
        );

        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path()
                .join("crates/octog/src/bootstrap/composition_root.rs"),
            "use crate::adapters::storage::SqliteRepo;\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 0, "stderr: {}", outcome.stderr);
    }

    /// The masked code keeps the byte length of the source, so a raw-source byte offset indexes
    /// the same character in both. Multi-byte characters are the case that used to break it.
    #[test]
    fn strip_non_code_preserves_byte_offsets() {
        let text = "// 中文注释\nlet s = \"日本語\"; /* ε */ let x = 1;\n";
        let code = strip_non_code(text);
        assert_eq!(code.len(), text.len());
        assert!(code.is_ascii());
        let offset = text.find("let x").expect("tail is present");
        assert_eq!(&code[offset..], "let x = 1;\n");
    }

    /// Negative control for the literal scanner: text inside any literal form stays out of the
    /// scan, including raw strings with several `#` and `//` inside a cooked string.
    #[test]
    fn literals_never_leak_into_the_scan() {
        // (source, whether the literal-free code must still contain `sqlx`)
        let cases = [
            ("const S: &str = \"sqlx\";\n", false),
            ("const R: &str = r#\"sqlx\"#;\n", false),
            ("const R: &str = r##\"use sqlx::Pool;\"##;\n", false),
            ("const C: u8 = b'\"';\n", false),
            ("const Q: char = '\\''; use sqlx::Pool;\n", true),
            // The fix under review: a `//` inside a literal no longer hides the rest of the line.
            ("const U: &str = \"http://x\"; use sqlx::Pool;\n", true),
        ];

        for (text, expect_sqlx) in cases {
            let code = strip_non_code(text);
            assert_eq!(
                code.contains("sqlx"),
                expect_sqlx,
                "unexpected scan result for {text:?}: {code:?}"
            );
        }
    }

    /// Block comments nest in Rust; the inner terminator must not end the outer comment.
    #[test]
    fn block_comments_nest() {
        let code = strip_non_code("/* outer /* inner */ use crate::adapters; */ let x = 1;\n");
        assert!(!code.contains("adapters"), "stripped text: {code}");
        assert!(code.contains("let x = 1;"), "stripped text: {code}");
    }

    /// Negative control for the word boundary in the forbidden-pattern matcher: `sqlx_code` and
    /// `_sqlx` are identifiers, not the crate, and must not be reported.
    #[test]
    fn forbidden_patterns_respect_word_boundaries() {
        assert!(FORBIDDEN_IN_CONTRACTS[0].0.is_match("use sqlx::Pool;"));
        assert!(
            !FORBIDDEN_IN_CONTRACTS[0]
                .0
                .is_match("fn f(sqlx_code: u8) {}")
        );
        assert!(!FORBIDDEN_IN_CONTRACTS[0].0.is_match("fn f(_sqlx: u8) {}"));
        assert!(
            FORBIDDEN_IN_CONTRACTS[5]
                .0
                .is_match("pub struct Boxed<T>(pub Row<T>);")
        );
    }

    /// A dependency reached through an inline path is as forbidden in `contracts/` as one
    /// reached through `use`.
    #[test]
    fn inline_dependency_path_in_contracts_is_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/Cargo.toml"),
            "[package]\nname = \"octog\"\n\n[dependencies]\nserde = \"1\"\nserde_json = \"1\"\n",
        );
        write(
            &dir.path().join("crates/octog/src/contracts/models.rs"),
            "pub fn f() -> String {\n    serde_json::json!({}).to_string()\n}\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1);
        assert!(
            outcome
                .stderr
                .contains("unauthorized external crate `serde_json`"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// Rust accepts raw identifiers in path segments, so `crate::r#adapters` is the same
    /// dependency as `crate::adapters`. A checker that stops at `#` reads the segment `r`,
    /// finds no layer called `r`, and reports success.
    #[test]
    fn raw_identifier_segment_is_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/domain/mod.rs"),
            "use crate::r#adapters::storage;\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        assert!(
            outcome
                .stderr
                .contains("`domain` must not depend on `adapters`"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// The crate's own name starts a crate-relative path, so `future_crate::adapters::…` from a
    /// second crate is a layer reference rather than an unknown external root.
    #[test]
    fn own_crate_name_resolves_like_crate() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write_second_crate(
            dir.path(),
            "pub fn f() { let _ = future_crate::adapters::storage::Repo::new(); }\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        assert!(
            outcome
                .stderr
                .contains("`domain` must not depend on `adapters`"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// A hardcoded `crates/octog` scan root exempts every crate a later phase adds, with no
    /// warning. Discovery from `crates/` keeps the gate fail-closed for that case.
    #[test]
    fn second_product_crate_is_scanned() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write_second_crate(dir.path(), "use sqlx::SqlitePool;\n");
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        assert!(
            outcome
                .stderr
                .contains("crates/future-crate/src/domain/mod.rs"),
            "stderr: {}",
            outcome.stderr
        );
        assert!(
            outcome
                .stderr
                .contains("sqlx may only appear in adapters/storage/"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// The product package sits at the workspace root (RFC 0291): a root manifest with a
    /// `[package]` table is a product crate and its layers are judged like any other crate's.
    #[test]
    fn root_package_is_scanned() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("Cargo.toml"),
            "[package]\nname = \"octog\"\n\n[dependencies]\nserde = \"1\"\n\n[workspace]\nmembers = \
             [\"crates/octog\"]\n",
        );
        write(&dir.path().join("src/lib.rs"), "pub mod domain;\n");
        write(
            &dir.path().join("src/domain/mod.rs"),
            "use crate::adapters::Thing;\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        assert!(
            outcome.stderr.contains("src/domain/mod.rs")
                && outcome
                    .stderr
                    .contains("`domain` must not depend on `adapters`"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// A root package without `src/` fails like any other product crate without sources; it is
    /// never skipped as "not a crate".
    #[test]
    fn root_package_without_src_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("Cargo.toml"),
            "[package]\nname = \"octog\"\n\n[workspace]\nmembers = [\"crates/octog\"]\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        assert!(
            outcome.stderr.starts_with("source directory not found:"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// A root manifest with a `[package]` table but no usable `name` is still the product
    /// package: its `src/` is scanned and a layer violation is reported, never skipped.
    #[test]
    fn root_package_without_a_name_is_still_scanned() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("Cargo.toml"),
            "[package]\nversion = \"0.1.0\"\n\n[workspace]\nmembers = [\"crates/octog\"]\n",
        );
        write(&dir.path().join("src/lib.rs"), "pub mod domain;\n");
        write(
            &dir.path().join("src/domain/mod.rs"),
            "use crate::adapters::Thing;\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        assert!(
            outcome.stderr.contains("src/domain/mod.rs"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// A `crates/` that exists but cannot be listed is a failure, never "no isolated crate":
    /// otherwise a root package could pass while the Supervisor was never inspected.
    #[test]
    fn unreadable_crates_directory_fails_even_with_a_root_package() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        std::fs::remove_dir_all(dir.path().join("crates")).expect("remove crates");
        std::fs::write(dir.path().join("crates"), "not a directory").expect("block crates/");
        write(
            &dir.path().join("Cargo.toml"),
            "[package]\nname = \"octog\"\n\n[dependencies]\nserde = \"1\"\n",
        );
        write(&dir.path().join("src/lib.rs"), "pub mod contracts;\n");
        write(
            &dir.path().join("src/contracts/mod.rs"),
            "pub mod models;\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        assert!(
            outcome.stderr.contains("crates/ directory cannot be read"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// A root package without a `crates/` directory is a complete workspace: nothing is
    /// missing, so the gate passes.
    #[test]
    fn root_package_without_crates_directory_passes() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(
            &dir.path().join("Cargo.toml"),
            "[package]\nname = \"octog\"\n\n[dependencies]\nserde = \"1\"\n\n[workspace]\nexclude = \
             [\"reference/\"]\n",
        );
        write_minimal_spec(dir.path());
        write(&dir.path().join("src/lib.rs"), "pub mod contracts;\n");
        write(
            &dir.path().join("src/contracts/mod.rs"),
            "pub mod models;\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 0, "stderr: {}", outcome.stderr);
    }

    /// A virtual root manifest contributes no crate: discovery of the `crates/` members is
    /// unchanged, and an empty workspace is still the fail-closed "no product crate" case.
    #[test]
    fn virtual_root_manifest_is_not_a_product_crate() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(
            &dir.path().join("Cargo.toml"),
            "[workspace]\nmembers = []\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1);
        assert!(
            outcome.stderr.starts_with("no product crate found:"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// A crate directory without `src/` is an error, not an empty scan: skipping it would make a
    /// half-created crate look clean.
    #[test]
    fn product_crate_without_src_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        std::fs::remove_dir_all(dir.path().join("crates/octog/src"))
            .expect("remove source directory");
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1);
        assert!(
            outcome.stderr.starts_with("source directory not found:"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// Writes a `crates/octog-supervisor` crate with the given dependency lines below the R1
    /// allow-list, so each rule sees exactly one offending edge.
    fn write_supervisor_crate(dir: &Path, extra_deps: &str) {
        let manifest = dir.join("crates/octog-supervisor/Cargo.toml");
        write(
            &manifest,
            &format!(
                "[package]\nname = \"octog-supervisor\"\nversion = \"0.1.0\"\n\n\
                 [dependencies]\ntokio = \"1\"\nserde = \"1\"\n{extra_deps}"
            ),
        );
        let src = dir.join("crates/octog-supervisor/src");
        write(&src.join("lib.rs"), "pub mod contracts;\n");
        write(
            &src.join("contracts/mod.rs"),
            "pub trait ProcessRunner {}\n",
        );
    }

    fn supervisor_tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/octog\", \"crates/octog-supervisor\"]\n\n\
             [workspace.metadata.octog]\nphase = 22\n",
        );
        dir
    }

    /// RFC 0269 §11 R1: a crate outside the Supervisor's allow-list is denied even though the
    /// Phase 22 row would let any other product crate use it.
    #[test]
    fn supervisor_dependency_outside_r1_is_denied() {
        let dir = supervisor_tree();
        write_supervisor_crate(dir.path(), "cargo-nextest = \"0.9\"\n");
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        assert!(
            outcome
                .stderr
                .contains("`cargo-nextest` violates R1 (RFC 0269 §11)"),
            "stderr: {}",
            outcome.stderr
        );
        assert!(
            !outcome.stderr.contains("Phase 22 allowlist"),
            "one edge, one finding: {}",
            outcome.stderr
        );

        let dir = supervisor_tree();
        write_supervisor_crate(dir.path(), "");
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 0, "stderr: {}", outcome.stderr);
    }

    /// RFC 0269 §11 R2 and R4: the business Runtime and the storage / SDK crates are denied by
    /// name, each under its own rule id.
    #[test]
    fn supervisor_business_and_storage_dependencies_are_denied_by_rule() {
        let cases = [
            ("octog", "R2"),
            ("sqlx", "R4"),
            ("rmcp", "R4"),
            ("agent-client-protocol", "R4"),
            ("axum", "R4"),
        ];
        for (dep, rule) in cases {
            let dir = supervisor_tree();
            write_supervisor_crate(dir.path(), &format!("{dep} = \"1\"\n"));
            let outcome = run(dir.path());
            assert_eq!(outcome.exit_code, 1, "{dep}: stderr: {}", outcome.stderr);
            assert!(
                outcome
                    .stderr
                    .contains(&format!("`{dep}` violates {rule} (RFC 0269 §11)")),
                "{dep}: stderr: {}",
                outcome.stderr
            );
        }
    }

    /// RFC 0269 §11 R3: the reverse edge is denied from any product crate, and a later crate does
    /// not escape the rule by not being `octog`.
    #[test]
    fn reverse_dependency_on_supervisor_is_denied() {
        let dir = supervisor_tree();
        write(
            &dir.path().join("crates/future-crate/Cargo.toml"),
            "[package]\nname = \"future-crate\"\n\n[dependencies]\nserde = \"1\"\n\
             octog-supervisor = { path = \"../octog-supervisor\" }\n",
        );
        write(
            &dir.path().join("crates/future-crate/src/lib.rs"),
            "pub mod domain;\n",
        );
        write(
            &dir.path().join("crates/future-crate/src/domain/mod.rs"),
            "pub const LEGAL_TRANSITIONS: u32 = 0;\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        assert!(
            outcome.stderr.contains(
                "crates/future-crate/Cargo.toml: dependency `octog-supervisor` violates R3 \
                 (RFC 0269 §11)"
            ),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// A renamed dependency is still the package it names, so `core = { package =
    /// "octog" }` cannot slip past R2 (nor the phase allow-list) under another key.
    #[test]
    fn renamed_dependency_is_judged_by_its_package() {
        let dir = supervisor_tree();
        write_supervisor_crate(
            dir.path(),
            "core = { package = \"octog\", path = \"../octog\" }\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        assert!(
            outcome
                .stderr
                .contains("`octog` violates R2 (RFC 0269 §11)"),
            "stderr: {}",
            outcome.stderr
        );
    }

    #[test]
    fn unknown_layer_is_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        minimal_tree(dir.path());
        write(
            &dir.path().join("crates/octog/src/foobar/mod.rs"),
            "pub fn f() {}\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1);
        assert!(
            outcome.stderr.contains("unknown layer `foobar`"),
            "stderr: {}",
            outcome.stderr
        );
    }
    /// An inherited dependency renamed at the workspace root is judged by its package, so
    /// `tokio.workspace = true` cannot slip `octog` past R2 under another key.
    #[test]
    fn inherited_workspace_dependency_is_judged_by_its_package() {
        let dir = supervisor_tree();
        write(
            &dir.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/octog\", \"crates/octog-supervisor\"]\n\n\
             [workspace.dependencies]\n\
             tokio = { package = \"octog\", path = \"crates/octog\" }\n\n\
             [workspace.metadata.octog]\nphase = 22\n",
        );
        write_supervisor_crate(dir.path(), "");
        write(
            &dir.path().join("crates/octog-supervisor/Cargo.toml"),
            "[package]\nname = \"octog-supervisor\"\nversion = \"0.1.0\"\n\n\
             [dependencies]\nserde = \"1\"\ntokio = { workspace = true }\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        assert!(
            outcome
                .stderr
                .contains("`octog` violates R2 (RFC 0269 §11)"),
            "stderr: {}",
            outcome.stderr
        );
    }

    /// `json = { package = "serde_json" }`: `contracts/` must not import the crate under the
    /// name the source uses, even though the manifest only names `serde_json`.
    #[test]
    fn renamed_dependency_is_flagged_in_contracts_by_its_alias() {
        let dir = supervisor_tree();
        let manifest = dir.path().join("crates/octog/Cargo.toml");
        let text = std::fs::read_to_string(&manifest).expect("read manifest");
        let text = text.replace(
            "[dependencies]",
            "[dependencies]\njson = { package = \"serde_json\", version = \"1\" }",
        );
        write(&manifest, &text);
        write(
            &dir.path().join("crates/octog/src/contracts/mod.rs"),
            "pub fn value() -> json::Value { json::json!({}) }\n",
        );
        let outcome = run(dir.path());
        assert_eq!(outcome.exit_code, 1, "stderr: {}", outcome.stderr);
        assert!(
            outcome
                .stderr
                .contains("references unauthorized external crate `json`"),
            "stderr: {}",
            outcome.stderr
        );
    }

    #[test]
    fn milestone_identifier_regex_matches_leading_phase_only() {
        for hit in [
            "struct Phase23BackgroundRunner;",
            "pub struct Phase3Bus;",
            "enum P23CConfig {}",
            "trait P21_ToolValidator {}",
            "type Phase14Notice = u8;",
            "fn Phase7Start() {}",
            "static Phase9TABLE: u8 = 9;",
            "pub struct Phase23;",
            "pub struct Phase23runner;",
            "pub struct r#Phase23;",
        ] {
            assert!(MILESTONE_IDENT_RE.is_match(hit), "{hit}");
        }
        for miss in [
            "struct BackgroundRunner;",
            "struct UnboundAttemptTaskRunner;",
            "struct P2pSocket;",
            "struct PascalCase;",
            "struct RunnerPhase23;",
            "struct Phase;",
            "struct PhaseScope;",
            "enum Phase { A, B }",
            "const PHASE23: u8 = 23;",
            "fn phase_run() {}",
            "// struct Phase23InComment;",
            "let s = \"struct Phase23InLiteral\";",
        ] {
            let code = strip_non_code(miss);
            assert!(MILESTONE_IDENT_RE.captures(&code).is_none(), "{miss}");
        }
    }

    #[test]
    fn milestone_identifier_report_names_file_and_line() {
        let root = Path::new("/repo");
        let path = Path::new("/repo/src/lib.rs");
        let mut report = Report::default();
        let code = "\nstruct Phase23BackgroundRunner;\n".to_string();
        check_milestone_identifiers(&mut report, root, path, &code);
        assert_eq!(
            report.violations,
            vec![
                "src/lib.rs:2: identifier `Phase23BackgroundRunner` is named after a roadmap phase; \
                 item names carry the role, the phase belongs in the doc comment"
                    .to_string()
            ]
        );
    }
}

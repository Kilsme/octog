# Repository Guidelines

This file defines the collaboration and execution rules for the **octog repository** (GitHub `octog/octog`) and applies to all AI hosts and human contributors. `CLAUDE.md` only imports this file; change rules here.

The specification (spec) is the single source of truth for requirements: [docs/PROJECT_SPEC.md](docs/PROJECT_SPEC.md). If this file conflicts with the spec, the spec wins, and this file should be corrected by PR.

New capabilities follow Discussion (optional) → RFC PR → implementation PR. Do not edit the spec directly to record an unreviewed design: a spec revision for an existing contract or a new phase ships in the same PR as its RFC (see `docs/rfcs/README.en.md`, "Relationship with the spec").

## Naming conventions

- **octog** is the repository name as well as the product name and code identifier: root package / library / binary `octog`, crate `octog-supervisor`, gate binary `octog-archcheck`, environment variable prefix `OCTOG_*`. Always use octog in code, documentation, commit messages, PRs, issues, and AI host replies; do not use any other repository or product name.
- Always link issues / PRs / RFCs as `https://github.com/octog/octog/...` (or `octog/octog#number`).

## Current status

- **Phases 0–19 are complete; Phase 20 is implemented and accepted, with acceptance based on the closing comment of #249; Phase 21 is implemented and accepted (Skill #273, Tool #274, Core #266), with acceptance based on the closing comments of #221 and #266; Phase 22 is implemented and accepted (contract RFC 0269, parent #222, P22-A #277, P22-B #278, P22-C #279, P22-D #280), with acceptance based on the closing comment of #222.** The repository keeps no phase report files; acceptance evidence (exact SHA, PASS / FAIL / BLOCKED / NOT_RUN) is recorded in the closing comment of the corresponding issue. Phase goals and ordering are defined in `docs/PROJECT_SPEC.md` §16–§17.
- Phase 19 delivered the contract, SQLite cursor, Feed Adapter, and Unix/Windows directory adapters; #234 delivered SignalMonitor, strict `[[signal_sources]]` configuration, and service wiring. The Windows directory adapter was closed out by #239; per RFC 0229 A11, verify Linux CI, Windows local, and macOS manual workflow evidence separately.
- Phase 23 (Declarative Agents and Sub-session Orchestration; contract RFC 0006, parent #8) is **in progress, not accepted**: P23-A (#9) is accepted (#13); P23-B (#10) is implemented and accepted (#18, #19, #22, #24), with acceptance based on the closing comment of #10; P23-C (#11) is implemented and accepted (#25, #27, #29, #30, #39, #40, #41, #42; final `main@8b1b3d2`), with acceptance based on the closing comment of #11, which holds the per-row PASS / PARTIAL / NOT_RUN record and the boundaries carried forward. `phase` is 23 and `yaml_serde` is introduced by P23-B. Do not raise `phase` past 23, and do not implement a slice before it is approved on its own Issue.
- P23-C (accepted) delivered: `WaitingChildren`, lineage / dispatch / inbox / quota / standing-authorization storage (migrations `0016`–`0020`), `SubTaskOrchestrator` with the seven `sys_*` tools behind the governed executor, fencing-checked dispatch and evidence writes, real child worktree + worker spawn, C-18 stop-evidence cancel cascade, immutable review snapshots with the cross-vendor rule (D7; `HarnessDescriptor.vendor` and an optional plugin manifest `vendor:`), and the worktree Drift Check. **Not wired into a brain turn yet** (library-level and assembled, but no caller): `SubTaskOrchestrator::spawn_worker`, `enforce_drift`, and `ReviewCoordinator` (no review tool exists). Also open: shell cancel mid-command with C-18 confirmation (C-22), `ask_timeout` into `ApprovalControl` (the gate is not assembled in the main composition root), and a Windows confirmed stop of a live worker (no process start-time source). Real ACP harness behaviour: NOT_RUN.
- “Contract exists”, “library-level implementation”, “production wiring”, and “real external verification” must be described separately. The current main service does not wire every existing module; Phase 18 specifically closed out Outbox, approval recovery, ticket binding, SSE/monitoring, and the trusted-host Router.
- Do not claim that unwired modules are reachable from the main service, and do not present mocks, targeted tests, or historical reports as current production verification.
- `docs/PROJECT_SPEC.md` §18 is the historical execution record for Phase 0, not a current phase instruction.
- Implement in the order of §16: **do not enter the next phase until the previous phase's acceptance passes**.

## Directory structure

Spec §3.1 defines the target structure; files for phases not yet started are not required in advance:

- The repository root is the **product package `octog`** (`Cargo.toml` declares both `[package]` and `[workspace]`; `src/`, `tests/`, `migrations/`, and `build.rs` live at the root, RFC 0291). It also retains **project-level metadata** (`README.md`, `README.zh-CN.md`, `LICENSE`, `AGENTS.md`, `CLAUDE.md`, `REVIEW.md`, `SECURITY.md`, `CONTRIBUTING.md`, `CHANGELOG.md`, `CODE_OF_CONDUCT.md`, `rust-toolchain.toml`, `.gitignore`, `.gitattributes`); this file and `docs/PROJECT_SPEC.md` form the “read before changing code” layer, and no separate architecture or implementation-plan documents are maintained.
- `docs/`: default location for project documentation. `docs/PROJECT_SPEC.md` is the spec (single source of truth for requirements); `docs/DEPLOYMENT.md` covers deployment and rollback; `docs/rfcs/` holds substantial design proposals.
- `src/` (root package `octog`, library name also `octog`, binary `octog`): layered internally as `contracts/`, `kernel/`, `domain/`, `runtime/`, `adapters/`, `bootstrap/`. Phase 0 landed `contracts/`, `domain/`, `kernel/`, `bootstrap/`; Phase 1 landed `adapters/engines/{registry,router}.rs`, `adapters/engines/{acp,llm}/`, and `bootstrap/composition_root.rs`; `runtime/` appears with Phase 3.
- `crates/octog-supervisor/`: independent product crate (RFC 0269), isolated from the business runtime; `crates/` only holds such isolated product crates.
- `tools/archcheck/`: architecture gate crate (binary `octog-archcheck`), delivered in Phase 0, enforcing the dependency directions in §3.2 and Ports purity in §4.6; the scan scope is the root package (root `Cargo.toml` declares `[package]`) plus every product crate under `crates/` (discovered by directory, so new crates are included automatically); recorded fixtures and negative controls are in `tools/archcheck/tests/`, with sources listed in `tools/archcheck/FIXTURES.md`. Tool crates are not product crates and must not be referenced by `crates/`.
- `tests/`: cross-component acceptance tests. Runtime data directories are created by the application at startup and are not committed.
- `tools/octog-eval/`: dev-only evaluation harness (binary `octog-eval`, RFC 0015 / Phase 24). It runs versioned regression datasets under `tools/octog-eval/datasets/` through deterministic L0/L1 graders and writes immutable evidence reports to `target/octog-eval/reports/`; it has no production interface, never grants release approval, and is a tool crate outside the product dependency allowlist. See `docs/EVALUATION.md`.

## Architecture invariants

These come from spec §3.2, §4.6, §8, §9, §10, and §11 and must be checkable, not left to discipline:

1. **Dependency direction**: `contracts/` depends on no infrastructure crate; `kernel/` and `domain/` do not depend on `runtime/` or `adapters/`; `runtime/` depends only on `contracts/`, `kernel/`, and `domain/`; `adapters/` implements the Ports in `contracts/`.
2. **Query boundary**: SQLite access appears only in `adapters/storage/`; wiring happens only in `bootstrap/composition_root.rs`; `main.rs` only loads configuration and starts the service.
3. **Ports purity**: trait signatures use only domain types, primitive types, and domain errors. `sqlx::Pool`, `sqlx::Transaction`, `sqlx::Row`, `rusqlite::Connection`, `reqwest::*`, `rmcp::*`, and `agent_client_protocol::*` are forbidden. Transaction handles must not leak; when same-transaction semantics are needed, the Adapter exposes a high-level method with explicit semantics.
4. **State machine**: Task state transitions may only follow the legal edges defined in `domain/task_fsm.rs`; illegal transitions return a domain error and must not be silently ignored or forced.
5. **Atomicity**: Task state, `task_events`, and `outbox` must be committed in the same `BEGIN IMMEDIATE` transaction; write transactions always use `pool.begin_with("BEGIN IMMEDIATE")`, never `pool.begin()` (DEFERRED fails directly with `SQLITE_BUSY` under concurrency).
6. **Side-effect ledger**: any call that may cause external side effects must first commit an `Executing` record in `operations` before the call is made; on restart, reconciliation must mark any `Executing` record as `Unknown`, and **automatic replay is forbidden**; the corresponding Task moves to `NeedsHumanCheck`.
7. **Approval and locks**: entering `WaitingApproval` must release the resource lock; after approval, reacquire the lock + verify the Worktree `HEAD` + atomically consume the 45-second one-time ticket; if `HEAD` drifted or unexpected changes exist, do not allow release and move to `NeedsHumanCheck`.
8. **Engine boundary**: ACP/MCP use only the official Rust SDKs; do not implement protocols from scratch. Child processes always use `env_clear()` + an explicit environment allowlist (on Windows also `USERPROFILE` / `APPDATA` / `LOCALAPPDATA` / `TEMP` / `TMP`; setting only `HOME` is not isolation); executables must be resolved per platform (npm on Windows installs `npx.cmd`, so try extensions per `PATHEXT`); closing a Session must reclaim the entire process tree, not just kill the direct child (on Windows use `taskkill /T /F`: all Job Object APIs are `unsafe`, and this repository forbids unsafe).
9. **Permission enforcement point**: every high-risk tool call must go through the Permission Handler; no bypass paths. Prompts, manifests, and separate processes are not security boundaries.
10. **Cancellation propagation**: from Phase 1 onward, use `CancellationToken` consistently and propagate it to all long-lived async flows (ACP child processes, ModelProvider requests and streaming responses, Tool Loop, Session lifecycle), and define the resource-cleanup order on cancellation. Phase 0 does not require this mechanism.

## Phase boundaries (Phases 21 and 22 accepted)

Phase goals and deliverables follow spec §16, and the dependency allowlist is defined by
`[workspace.metadata.octog] phase` in the root `Cargo.toml`; this file does not maintain a duplicate list, to avoid two sources of truth.

- Phase 20 delivered Notification Policy, the Notice ledger/Dispatcher, Inbox API, and notification DLP via #247 → #248 → #249;
  no external notification channel is configured by default. Phase 21's contract is fixed by RFC 0268 (#221 → PR #268, tracked by #262):
  the three pipelines — Skill Tier write, Tool Docker verification, and Core core-change — are wired in `build_persistent` only when
  `[evolution]` is configured (`evolution_skill()` / `evolution_tool()` / `evolution_core()`, counter `evolution_metrics()`), with no HTTP entry point;
  Tool verification is the only allowed production wiring of the Docker Sandbox Adapter, and the Core Worktree and cargo gate Adapter are wired only at that same place
  (RFC 0268, spec §14.1 / §17.6); Core has no automatic merge path. Phase 21 acceptance is based on the Issue closing comment.
- Phase 22 (implemented and accepted, parent #222, `main@24c5f9a`) has its contract fixed by RFC 0269 (P22-A #277): independent product crate
  `crates/octog-supervisor`, per-boot boot identity and `/healthz` JSON identity, bounded startup probing, redirects forbidden,
  exit classification, explicit stable anchor, at-most-once controlled fallback (reset → one rebuild → one restart),
  sanitized diagnostics, and separation of Supervisor from TaskWatchdog.
  P22-B (#278) delivered the `crates/octog-supervisor` skeleton, archcheck isolation rules R1–R4, octog's boot identity,
  `/healthz` JSON, exit codes 2/3/4, and the data-directory lease; P22-C (#279) delivered the pure decision core `src/domain/decision.rs`
  (probe budget, classification, E0–E6, single-count, sanitization); P22-D (#280) delivered the Port (`src/contracts`), real Adapters
  (`src/adapters/{process,probe,git,anchor,clock}.rs`), the executor `src/bootstrap/run.rs`, the binary
  `octog-supervisor run | anchor --config <file>`, D-01…D-11 integration tests (scripted fake child processes + temporary Git repositories),
  and the `#[ignore]` E-01, and fixed the run procedure, anchor writes, exit codes, and Windows rebuild output directory in `docs/DEPLOYMENT.md`.
  Implementation-time amendments to RFC 0269: on Windows, default `child_env` includes `SystemRoot` (needed for Winsock initialization); §7 step 1 —
  if the child process tree is not confirmed terminated (`ChildNotStopped`, exit code 21), reset must not execute. Acceptance is based on the #222 closing comment;
  `web-ai-review`, E-01 real end-to-end, and Windows real process-tree termination are NOT_RUN — see that comment for details.
  The 2026-12-24 YAML amendment also makes Supervisor `--config` strict YAML, adds `yaml_serde` to R1,
  and records `v72_supervisor_yaml_serde_allowed` / `v73_supervisor_unlisted_dep_denied`; no TOML compatibility layer exists.
- The current dependency gate scope is Phase 23: root `Cargo.toml` `phase = 23`, the Phase 23 row of `PHASE_SCOPES`
  (Phase 22 cumulative set plus the only Phase 23 dependency, `yaml_serde =0.10.7`, RFC 0006 §1.3 / spec §15.2; fixtures `v70_phase23_allowlist` / `v71_phase23_yaml_serde_before_phase23_denied`), the Windows-only constraints in `PHASE_TARGET_SCOPES`,
  Supervisor isolation rules (RFC 0269 §11 R1–R4, matched by crate name: `crates/octog-supervisor` may depend only on
  tokio / tokio-util / serde / serde_json / yaml_serde / thiserror / anyhow / tracing / reqwest / getrandom (plus tempfile for dev), and must not depend on octog / sqlx / rmcp / agent-client-protocol / axum; no other product crate may
  depend on `octog-supervisor`; `package =` renames are judged by the real package name), and fixtures `v57_phase22_allowlist` /
  `v58_supervisor_depends_on_core_denied` / `v59_core_depends_on_supervisor_denied` /
  `v60_supervisor_storage_dep_denied` are delivered with P22-B (#278); the YAML amendment adds
  `v72_supervisor_yaml_serde_allowed` / `v73_supervisor_unlisted_dep_denied`. Earlier Phase 21 scope: root `Cargo.toml` `phase = 21`, known boundary
  of the Phase 21 row in `PHASE_SCOPES`: rules match `package.name` and dependency keys and do not resolve `[workspace.dependencies]` aliases or `path` crates;
  renaming the Supervisor crate itself is outside coverage (RFC 0269 §11).
  (Cumulative list identical to Phase 19 — Phase 21 adds no dependencies; the Phase 19 row adds, on top of Phase 18, the only Windows-only allowed dependency per RFC 0229 A3, `cap-primitives`),
  the Windows-only constraints in `PHASE_TARGET_SCOPES`, fixtures `v51_phase19_allowlist` / `v52_phase19_denied` / `v53_phase19_windows_only_denied` /
  `v54_phase19_cap_std_denied` / `v55_phase21_allowlist` / `v56_phase21_denied`, and spec §15.2/§16 are aligned. New dependencies in later phases follow the same rule.
- Introduce `uuid` only when domain ID types, interface signatures, or tests genuinely need to generate or represent UUIDs; do not add it as a placeholder. The complete per-phase allowlist is the `PHASE_SCOPES` table in `tools/archcheck`, corresponding one-to-one with spec §15.2 and §16.
- Do not modify the state machine, locks, approval, or ledger invariants in the spec for convenience.
- Do not enter the next phase until the previous phase's acceptance passes; acceptance evidence is the closing comment of the corresponding Issue.

## Architecture gate (fixed gate)

`tools/archcheck` (binary `octog-archcheck`) is the mandatory gate delivered in Phase 0 and **must stay green in every subsequent phase**; it is not an optional helper script, and relaxations via `if:`, `continue-on-error`, or comments are not allowed.

**How to run**

- From the root: `cargo run --locked --quiet -p octog-archcheck`
- From any directory or subtree: `octog-archcheck [--root <dir> | --root=<dir>]`; without `--root`, it searches upward from the current directory for the workspace root.
- Exit codes: `0` no violations; `1` violations (prints `file:line:reason` for each); `2` argument error. Only the exit code decides pass/fail; output is for locating issues.
- Read-only: writes no files; safe to run in read-only workspaces, CI, and disposable copies.

**Boundary rules (scan scope)**

- Scans the root package (when the root `Cargo.toml` declares `[package]`) and every product crate under `crates/` that declares a `Cargo.toml`, discovered by directory; crate names are not hardcoded, so new product crates are included automatically.
- Does not scan `tools/`, `reference/`, or `target/`: `tools/` contains tool crates, and `reference/` is a read-only snapshot.
- A product crate (including the root package) missing `src/` fails immediately instead of degrading to “0 files scanned”; if there is neither a root package nor any product crate under `crates/`, it also fails.

**What is checked**

1. Dependency direction (spec §3.2), including restrictions for `main.rs` as the root layer (only `contracts` and `bootstrap` allowed).
2. Ports purity and external crate allowlist in `contracts/` (spec §4.6); same-name words in comments and literals do not count, but any path form in code counts.
3. Storage drivers appear only in `adapters/storage/` (spec §11.1).
4. In `bootstrap/`, only `composition_root.rs` may reference `adapters/`.
5. Direct dependencies of each product crate fall within the **current phase** allowlist (spec §15.2, §16). The allowlist check covers `[dependencies]`, `[dev-dependencies]`, `[build-dependencies]`, and their respective `[target.<spec>…]` forms; `[workspace.dependencies]` does not count, because declaring versions at the root does not create a dependency for a product crate — a crate that actually uses the dependency must list it in its own table. Tool crates under `tools/` are not limited by this allowlist but must not be referenced by `crates/`.
6. Supervisor isolation (RFC 0269 §11, R1–R4): `crates/octog-supervisor` may depend only on its own allowlist and must not depend on octog, storage drivers, or protocol SDKs; no other product crate may depend on it. Violations include the rule number (`violates R1/R2/R3/R4 (RFC 0269 §11)`).
7. Spec §3.1 conformance: parse the architecture tree in `docs/PROJECT_SPEC.md` §3.1 and verify every path exists with a matching type (file/directory); entries annotated `[planned]` are skipped and counted in passing output. For the real production root, also check reverse coverage: every actual directory under `src/adapters/` must appear in §3.1 or in the reverse allowlist. Violations print `docs/PROJECT_SPEC.md:<line>` and the actual path.
8. Milestone identifiers: no `struct`, `enum`, `trait`, `type`, `fn`, `const` or `static` in a product crate is named after a roadmap phase (`Phase23BackgroundRunner`, `P21CLaunch`); the name carries the long-lived role and the phase belongs in the doc comment. `tools/` is not scanned. Violations print `file:line` and the identifier.

**Extension contract (must be done together when changing the gate)**

- Every new rule or behavior change needs corresponding fixtures: add or modify `tools/archcheck/tests/fixtures/vNN_*/{tree,expected}`, update the case row in `FIXTURES.md` and the negative-control row naming which case fails when that check is broken, and keep `EXPECTED_CASES` equal to the actual number of fixture directories.
- Fixtures go through the public entry point `run()` and compare exit code / stdout / stderr byte-for-byte; do not test internal helpers; expected output must be generated by the real binary, never guessed by hand.
- When entering a new phase or introducing that phase's dependencies, phase the allowlist in the **same PR** and sync spec §15.2/§16; otherwise the architecture job fails immediately.

**Phase mechanism for the dependency allowlist (do not build another one)**

- The single source of truth for the phase is `[workspace.metadata.octog] phase` in the root `Cargo.toml`; the `PHASE_SCOPES` table in `tools/archcheck` gives the **cumulative** dependency and dev-dependency list per phase.
- Missing key = Phase 0 (the strictest row): omitting it or writing a fallback only makes the gate stricter and never permits later-phase dependencies.
- The current gate implementation covers phases only up to Phase 23; Supervisor dependencies are additionally constrained per crate by R1–R4 (see “Phase boundaries”), and its manifest is judged only by R1, not again by a phase row. When a later phase introduces that phase's dependencies, extend the allowed range and cumulative list in the same prerequisite PR. Non-integer or out-of-range phases fail with `exit 1` and print the allowed set.
- Introducing a new dependency is always three coordinated changes in the same PR: `phase` in the root `Cargo.toml`, the corresponding row in `PHASE_SCOPES`, and spec §15.2 “introduced phase” column / §16 deliverables.
- Existing fixtures `v28_phase1_allowlist`, `v29_phase1_denied`, `v30_phase_undefined`, and `v31_phase_not_integer` pin the four behaviors “allowed”, “denied”, “out-of-range phase”, and “non-integer phase”; `v32_target_dep_denied`, `v33_target_dev_dep_denied`, and `v34_build_dep_denied` pin denial of the three non-top-level dependency tables; `v35_phase_undeclared` pins “undeclared phase falls back to Phase 0”.

## Technical constraints

- **Toolchain**: `rust-toolchain.toml` pins `1.95.0` with `rustfmt` and `clippy`. Install missing components with `rustup component add` first; never skip checks.
- **Storage** (from Phase 4): `sqlx 0.9` with `default-features = false` + `runtime-tokio`, `sqlite-bundled`, `macros`, `migrate`. Do not use the `sqlite` feature (it also enables `sqlite-load-extension`, which is an `unsafe` API since 0.9). Connection configuration, `synchronous`, migrations, and `SQLX_OFFLINE` requirements are in spec §11.1.
- **Time and digests**: times are stored as integer epoch milliseconds; `args_hash` must be SHA-256 over Canonical JSON and must not hash arbitrary serialization output directly.
- **SDK versions**: do not write SDK APIs, crate versions, or features from memory. Check official documentation and releases before implementation and record the verification date; build a minimal spike for unconfirmed APIs first.

## Acceptance commands

For each phase acceptance (run from the repository root; all must genuinely pass; the same set for Phase 0 is in spec §18.3):

```
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo run --locked --quiet -p octog-archcheck
```

The standalone binary check below and all-target Clippy are both required. Run both from the
workspace root with the pinned Rust toolchain, the committed lockfile and no extra feature flags.
CI runs this check first in the `clippy` matrix job and a failure fails that job. It type-checks
the selected binary with workspace resolution on the runner's host target. This catches missing
production features masked by dev-dependencies. It does not link the binary, isolate features
from the workspace or cover other targets. Branch protection is configured separately on GitHub.

```
cargo check --locked -p octog --bin octog
```

Test-isolation check (spec §3.3 TI-1 / TI-2 rules, run by the CI `test-isolation` job):

```
cargo run --locked --quiet -p octog-archcheck --bin octog-test-isolation
```

Confirm new commands are reproducible locally before adding them to this file and CI.

CI also has a fail-closed `Verify sqlx offline metadata` check: when the root package or any manifest under `crates/` has a `sqlx` dependency, `.sqlx/` matching `SQLX_OFFLINE=true` must be committed; Phase 4 has already introduced `sqlx`, so this check must actually pass and must not take the not-applicable branch. It is an additional CI gate, not a local acceptance command.

## Language rules

The repository contains both Chinese and English text. English is the default for external-facing content, with Chinese translations kept alongside; follow the location-based rules below and do not mix languages.

| Location | Language | Sync requirement |
| --- | --- | --- |
| Code (`src/**`, `tests/**`, `crates/**`, `tools/**`, `build.rs`, and scripts/configuration/templates under `.github/**`) | **English only** | — |
| `README.md` / `README.zh-CN.md` | English / Chinese | Both versions kept in sync |
| Operations and index docs (`docs/README.md`, `docs/API.md`, `docs/CONFIGURATION.md`, `docs/DATA_LAYOUT.md`, `docs/DEPLOYMENT.md`, `docs/TROUBLESHOOTING.md`) and matching `*.zh-CN.md` | English / Chinese | Both versions kept in sync |
| `docs/rfcs/NNNN-*.md` / `NNNN-*.en.md` | Chinese / English | Both versions kept in sync |
| `docs/PROJECT_SPEC.md` | Chinese (English translation submitted separately) | Kept consistent with implementation and spec revisions |
| Issue titles and bodies, PR titles and bodies, Discussion posts and comments, commit messages | **English** | Chinese translation may be attached but does not replace the English body |
| Collaboration docs (`AGENTS.md`, `.github/workflows/AGENTS.md`, `CONTRIBUTING.md`, etc.) | `AGENTS.md` and `.github/workflows/AGENTS.md` are English; other collaboration docs remain Chinese (current state) | External-facing conclusions must be understandable to English readers |

1. **No Chinese in code**: identifiers, line comments, doc comments (`//!`, `///`), logs, error messages, and test assertion messages must all be English. Source code must not contain Chinese characters or Chinese comments; when a Chinese explanation is needed, put it in `docs/` or the PR description. Self-check (works on POSIX / macOS / Git Bash without GNU `grep -P`; empty output means pass):

   `find src tests crates tools .github build.rs -type f \( -name '*.rs' -o -name '*.toml' -o -name '*.yml' \) -exec perl -CSD -ne 'print "$ARGV:$.:$_" if /\p{Han}/; close ARGV if eof' {} +`

   (`close ARGV if eof` is required: `$.` does not reset between files in `@ARGV`, so without it the reported line numbers accumulate from the second file onward. The only allowed Chinese text in code is the existing intentional Unicode test data in `tools/archcheck/src/lib.rs` and `tools/archcheck/tests/isolation_fixtures/f6_home_env_after_unicode_comment/`, which verify comment stripping and byte-offset handling; do not add Chinese anywhere else.)

2. **English-default README with a Chinese copy**: `README.md` is the English primary version and `README.zh-CN.md` is the Chinese version. Changing one requires changing the other in the same PR, and both keep language-switch links at the top.

3. **Every RFC exists in both Chinese and English**: submit `docs/rfcs/NNNN-name.md` (Chinese) and `docs/rfcs/NNNN-name.en.md` (English) with the same number and semantically identical content; see the “Language requirement” section of [docs/rfcs/README.en.md](docs/rfcs/README.en.md). An RFC with only one version does not enter review.

4. **Issues, PRs, and Discussions are in English**: PR titles follow conventional commit style (`feat:`, `fix:`, …); PR bodies use the English `.github/pull_request_template.md` and check items are ticked in English. Issues, PR bodies, and Discussions must be written in English; a Chinese translation may be attached but does not replace the English text.

5. **Commit messages are in English**: keep them consistent with PR language to avoid mixed Chinese/English history. This rule applies from the moment it is written; historical commits are not rewritten.

6. **Docs are English-first**: operations and index docs use English as the default primary version, with Chinese translations at matching `*.zh-CN.md` paths; new or modified docs must update both copies. `docs/PROJECT_SPEC.md` is still Chinese and its English translation will be submitted separately; until the English version lands, spec revisions stay Chinese and may include an English summary in the PR.

## Code style

- `cargo fmt --all -- --check` produces no diff; `cargo clippy --locked --workspace --all-targets -- -D warnings` produces no warnings.
- Type and function names describe the long-lived role or behavior, never the roadmap milestone, slice, PR/issue number, or review round that introduced them (`Phase23BackgroundRunner`, `Review2Handler` are forbidden; `octog-archcheck` denies the phase form, the rest is caught in review). Phase history belongs in doc comments.
- New files start with these two header lines: `// Copyright (c) 2026 octog Authors.` and
  `// SPDX-License-Identifier: Apache-2.0` (the full license text is in the root `LICENSE`; copying it into every file is not required);
- Public APIs must have doc comments; branches involving approval, permissions, credentials, or recovery must document the enforcement point and failure semantics.
- Classify errors explicitly: use `thiserror` enums for domain errors and `anyhow` in boundary layers for context; do not pass control flow through string matching.
- Comments explain only non-obvious intent (why the enforcement exists, what happens on failure), not what the code does; comments, doc comments, logs, and assertion messages are always English.

## Test rules

- Tests protect observable behavior and security invariants; do not add assertion-free tests to inflate coverage.
- Failure paths must be covered: cancellation, timeout, partial failure, retry, idempotency, crash recovery, permission denial. Spec §17 lists the minimum test matrix per phase.
- Time-, concurrency-, and filesystem-related tests must avoid brittle assertions; inject a controllable clock or temporary directory when needed.
- Mocks and scripted fixtures prove only local handling, not that a real Engine, real MCP Server, or real host has been verified; state verification boundaries honestly in the PR.
- Add a regression test first when fixing a reproducible defect.

## Public documentation content

This is a public repository; merged content is a permanent public record:

- Do not name customers, partners, or internal projects; use neutral wording.
- Do not link SSO-protected internal docs, internal chats, or tickets; cite only public issues / PRs / RFCs / upstream docs.
- Code examples in docs must match the spec; when the spec changes, update related docs.

## Security and logging

- Logs, events, and traces must not contain credentials, tokens, full prompts, model output, or sensitive paths.
- Child processes receive only the access needed for their task; Scoped Tokens must be bound to task_id / session_id and have a TTL.
- Report security vulnerabilities privately per [SECURITY.md](SECURITY.md); do not open public issues.

## Commits and PRs

- Commit titles use conventional commits: `feat:`, `fix:`, `docs:`, `chore:`, `refactor:`, `test:`; **titles and bodies must be in English** (see “Language rules”).
- PR titles and bodies are always in English; explain motivation, behavior/API/docs/test changes, breaking changes, the verification commands actually run, and their results, using `.github/pull_request_template.md`.
- When reporting verification, state the tested commit and the specific checks; an earlier green run does not mean the current change passes.
- Do not fabricate `cargo` / test / architecture gate results; state explicitly which checks were not run.

## CI

Read [.github/workflows/AGENTS.md](.github/workflows/AGENTS.md) before changing CI. CI automates only commands documented in this file and is fail-closed: missing workspace, architecture gate, or sqlx offline metadata fails directly, without `if:` skips or `continue-on-error` fallbacks.

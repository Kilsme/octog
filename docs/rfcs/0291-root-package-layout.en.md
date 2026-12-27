---
title: "RFC 0291: Repository Layout — The Product Package at the Root"
description: "Layout proposal: move the product package to the repository root and rename it to octog, keep only the isolated octog-supervisor under crates/, and let archcheck discover both the root package and the product crates under crates/."
---

[简体中文](0291-root-package-layout.md) | English

- Proposal Name: `root_package_layout`
- Start Date: 2026-12-20
- RFC PR: [octog/octog#291](https://github.com/octog/octog/pull/291)
- Tracking Issue: [octog/octog#289](https://github.com/octog/octog/issues/289)
- Supersedes: [#276](https://github.com/octog/octog/issues/276) (repository layout proposal, closed in favour of this RFC)

# Summary

The Cargo layout today is a virtual workspace plus `crates/octog-core`. `octog-core` holds all
six layers (`contracts`, `kernel`, `domain`, `runtime`, `adapters`, `bootstrap`), `migrations/`
and `tests/`: it is the whole product, not a "core". Meanwhile the repository root already acts
as the project root (`[workspace.metadata.octog] phase`, `[workspace.dependencies]`, `.sqlx/`)
and relies on workarounds such as `default-run = "octog"` to make root commands usable.

This RFC moves the product package to the repository root and renames it to `octog`:

```text
octog/
├── Cargo.toml          # [package] name = "octog" + [workspace]
├── build.rs
├── src/                # contracts / kernel / domain / runtime / adapters / bootstrap
├── migrations/
├── tests/
├── crates/
│   └── octog-supervisor/   # the product crate that must stay isolated from the Runtime (RFC 0269)
└── tools/archcheck/
```

From now on `crates/` only holds product crates that need isolation. The gate's discovery rule
changes accordingly: "the root is a product crate when its `Cargo.toml` declares `[package]`,
plus every directory under `crates/` with a `Cargo.toml`", with fixtures and negative controls
for the new rule.

# Motivation

1. **The names describe the product, not the build tool.** `crates/` is a Cargo term; with a
   single product package it carries no information, and the `-core` suffix suggests a
   core/periphery split that does not exist.
2. **The root is the project root.** `phase`, `[workspace.dependencies]`, `.sqlx/` and
   `Cargo.lock` all live at the root; with a root package `sqlx::migrate!("./migrations")` and
   the `CARGO_MANIFEST_DIR`-based lookups become "manifest directory = workspace" and the
   `../..` hops disappear.
3. **The `default-run` workaround goes away.** The root package is what `cargo run` picks.
4. **Every path is one segment shorter.** `src/runtime/` instead of
   `crates/octog-core/src/runtime/`.

# Goals

- One mechanically verifiable PR; no state-machine, lock, approval or ledger invariant changes,
  no phase-scope change (`phase = 22` stays), no new dependency.
- The gate stays fail-closed for the new layout: the root package must be scanned; a root
  package without `src/` must fail; no root package and an empty `crates/` must fail.
- Supervisor isolation (RFC 0269 §11 R1–R4) keeps its meaning: the business package name in R2
  changes from `octog-core` to `octog`; nothing else moves.

# Non-goals

- No per-layer crate split (`octog-contracts` and friends). Layer boundaries stay path-based
  in archcheck; a split needs an internal-crate exemption in the phase check, one phase row per
  crate and its own RFC, and is deferred until a gate escape or a third product crate justifies it.
- `crates/octog-supervisor` and `tools/` stay where they are; `tools/archcheck` must remain
  under `tools/` (discovery is "the root package plus every `Cargo.toml` directory directly
   under `crates/`"; `tools/` is not part of it).
- Historical fixtures unrelated to the layout are not re-recorded: the synthetic trees under
  `tools/archcheck/tests/fixtures/v*` keep `crates/octog-core` as a **synthetic** product crate
  name; they prove that the `crates/*` discovery rule still holds.
- Historical design records (RFC 0268 / 0269) originally kept the `octog-core` wording; the
  repository has not cut a release, so #75 later replaced it with the current name and paths.

# Design

## 1. Root manifest

The root `Cargo.toml` declares both `[package]` (`name = "octog"`, `[lib] name = "octog"`,
`[[bin]] name = "octog"`) and `[workspace]` (`members = ["crates/octog-supervisor",
"tools/archcheck"]`). `[workspace.package]`, `[workspace.dependencies]` and
`[workspace.metadata.octog]` are unchanged; the product dependency tables move into the root
manifest. The `Cargo.lock` diff is the package rename plus alphabetical reordering.

## 2. Sources, tests and migration paths

`src/`, `tests/`, `migrations/` and `build.rs` move with `git mv`, so `git log --follow` keeps
the history. The points that must follow:

- Library crate name `octog_core` → `octog` (`use octog::…`).
- `CARGO_MANIFEST_DIR/../..` (the Core source directory, the E-01 checkout, the `primary_checkout`
  check) → `CARGO_MANIFEST_DIR`.
- Core `allowed_paths` examples and tests change from `crates/octog-core/src/runtime/` to
  `src/runtime/`; the path policy compares relative components and never depended on a
  `crates/` prefix. `FORBIDDEN_CORE_PATHS` is unchanged.
- The Supervisor's `DEFAULT_REBUILD_COMMAND` changes from `-p octog-core` to `-p octog`;
  `rebuild_command` is an operator-visible default (see "Compatibility").

## 3. archcheck discovery rule

`product_crates(root)`:

1. a parsable root `Cargo.toml` with a `package.name` → the root is a product crate (listed first);
2. every directory under `crates/` with a `Cargo.toml` → a product crate (sorted by directory);
3. neither → `no product crate found`, exit 1;
4. any product crate (including the root package) without `src/` → `source directory not found`,
   exit 1.

A virtual root manifest (no `[package]`) contributes no crate, so the existing 60 fixtures stay
byte-identical. `layer_of`, storage-driver placement, the `main.rs` root-layer rule and R1–R4
all key on each crate's own `src/`, so none of them changes for a root package.

## 4. Fixtures and negative controls

| Case | Proves |
| --- | --- |
| `v58_supervisor_depends_on_core_denied` (re-recorded) | In the real layout the root package is the business Runtime; a Supervisor depending on it trips R2 |
| `v61_root_package_layer_denied` | `src/domain/` in the root package importing `crate::runtime` is reported |
| `v62_root_package_missing_src` | A root package without `src/` fails instead of being skipped as "not a crate" |

Negative controls (`FIXTURES.md`): scanning only `crates/` turns `v61` and `v58` green; treating a
root package without `src/` as no crate changes the `v62` stderr to `no product crate found`.
`EXPECTED_CASES = 63`.

# Alternatives considered

| Option | Verdict |
| --- | --- |
| A. #276 as written: `crates/octog-core` → a `octog/` directory | Same change surface but one more directory named after the repository; strictly dominated by this RFC |
| C. Cosmetic only (`api/`, `scripts/`, `docs/{spec,rfcs,adr}/`) | `config/` already exists, `api/` and `scripts/` have nothing to hold, moving `docs/` breaks links; equivalent to doing nothing |
| D. Split by layer into crates | The only option with structural payoff, but `check_phase_dependencies` has no internal-crate exemption, R2 must generalize to "every product crate but itself", and each crate needs a phase row; it is a gate-contract change that needs its own RFC |

# Compatibility

- **Binary and CLI**: the `octog` binary name, exit codes and `/healthz` are unchanged. `cargo
  run` at the root behaves the same; `cargo run -p octog-core` no longer exists and becomes
  `cargo run -p octog`.
- **Library crate name**: downstream `use octog_core::…` becomes `use octog::…`. The repository
  is `publish = false`; there are no external downstream users.
- **Supervisor default `rebuild_command`**: `cargo build --locked --release -p octog-core` →
  `cargo build --locked --release -p octog`. Deployments that set `rebuild_command` explicitly
  are unaffected; an old Supervisor configuration relying on the default must be updated together
  with the checkout (the old command fails on the new checkout because the package no longer
  exists, which fails closed).
- **Core `allowed_paths`**: `crates/octog-core/src/runtime/` in user configuration becomes
  `src/runtime/`; the old value matches no path in the new layout, so Core refuses rather than
  allowing.
- **Data directory and migrations**: migration content and order are unchanged; the data
  directory layout is unchanged.

# Security

No new dependency, permission surface or child process. The gate stays fail-closed; the only
change to Supervisor isolation is the name of the forbidden business package.

# Traceability

Acceptance: `cargo fmt --all -- --check`, `cargo clippy --locked --workspace --all-targets
-- -D warnings`, `cargo test --locked --workspace`, `cargo run --locked --quiet -p
octog-archcheck`; evidence is recorded in the Tracking Issue's closing comment.

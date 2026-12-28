# Fixture corpus

`tests/fixtures/` is the regression corpus for this gate. Each case pairs an input tree with the
exact output the checker must produce: exit code, stdout and stderr, compared byte for byte by
`tests/fixtures_corpus.rs` (library level and binary level).

## Provenance

| Item | Value |
| --- | --- |
| Oracle | `scripts/check_architecture.py` at commit `a94a097` (deleted by the port; recover with `git show a94a097:scripts/check_architecture.py`) |
| Interpreter used to record the oracle cases | CPython 3.13.12 |
| Recorded on | 2026-12-13 |
| Spec-derived cases reviewed on | 2026-12-13 (review rounds `PR #2`, `PR #7`, and the self/glob follow-up) |
| Phase-scope cases `v28`–`v31` recorded on | 2026-12-14 (phase-aware allowlist, spec §15.2) |
| Phase 8 scope cases `v43`–`v44` recorded on | 2026-12-16 (Operation Ledger review phase, spec §15.2/§16) |
| Phase 18 scope cases `v49`–`v50` recorded on | 2026-12-17 (Runtime Closure phase, spec §15.2/§16) |
| Phase 19 scope cases `v51`–`v52` recorded on | 2026-12-18 (Zero-Cost Signal Ingestion phase, RFC 0229, spec §15.2/§16) |
| Phase 21 scope cases `v55`–`v56` recorded on | 2026-12-19 (Controlled Evolution phase, RFC 0268, spec §15.2/§16) |
| Phase 22 scope cases `v57`–`v60` recorded on | 2026-12-20 (Immutable Process Supervisor, RFC 0269 §11; output of the real `octog-archcheck` binary) |
| Phase 23 scope cases `v70`–`v71` recorded on | 2026-12-23 (Declarative Agents, RFC 0006 §1.3 / spec §15.2: `yaml_serde =0.10.7` is the only Phase 23 dependency; output of the real `octog-archcheck` binary) |
| Supervisor R1 cases `v72`–`v73` recorded on | 2026-12-24 (RFC 0269 §4b YAML amendment: `yaml_serde` joins the Supervisor's R1 allow-list; output of the real `octog-archcheck` binary) |
| Milestone-identifier cases `v74`–`v75` recorded on | 2026-12-28 (`Phase23BackgroundRunner` was renamed by #110; the gate now denies the pattern; output of the real `octog-archcheck` binary) |
| `v30_phase_undefined` re-recorded on | 2026-12-23 (the allowed-phase list in its message now ends with `23`; same rule, same exit code; previously re-recorded 2026-12-20 for `22`) |
| Root-package cases `v58`, `v61`–`v62` recorded on | 2026-12-20 (the product package moved to the repository root, RFC 0291; output of the real `octog-archcheck` binary) |
| Dependency-table coverage cases `v32`–`v35` recorded on | 2026-12-14 (target, build and undeclared-phase tables) |
| Spec §3.1 conformance cases `v63`–`v66` recorded on | 2026-12-21 (spec tree path/type checks, `[planned]` marker and missing spec, output of the real `octog-archcheck` binary) |

A case's `expected/` files come from one of two sources, marked in the table below:

- **oracle** — the exact output the Python gate produced for that tree. Those expectations were
  not edited except for the one cleanup noted under "Deltas from the oracle".
- **spec** — written from the message format and the rule in `docs/PROJECT_SPEC.md`, then run
  against the implementation. Any disagreement was treated as a defect in one of the two, not as
  a reason to overwrite the expectation.

Re-recording an **oracle** case requires the deleted script:

```bash
rm -rf /tmp/oracle && mkdir -p /tmp/oracle/repo/scripts
cp -r tools/archcheck/tests/fixtures/<case>/tree/. /tmp/oracle/repo/
git show a94a097:scripts/check_architecture.py > /tmp/oracle/repo/scripts/check_architecture.py
python3 /tmp/oracle/repo/scripts/check_architecture.py   # oracle output for that tree
```

The copy into `scripts/` is required because the oracle located the repository root from its own
file path. `octog-archcheck` takes the root explicitly (`--root`) or derives it from the current
directory, so fixtures need no scaffolding. The oracle reference stays in git history, which is
what keeps the recorded expectations auditable.

## Layout

```
tests/fixtures/<case>/
  tree/            # input: a minimal repository the checker is run against
  expected/
    exit_code      # "0" or "1", one line
    stdout         # exact bytes written to stdout
    stderr         # exact bytes written to stderr
```

## Cases

| Case | Source | Target |
| --- | --- | --- |
| `c0_pass` | oracle | Clean minimal tree: exit 0, `5 source files, 2 layer dependency edges` |
| `c1_composition_root_pass` | spec | `bootstrap/composition_root.rs` wires an adapter: allowed (§3.2 item 6) |
| `v1_layer_reverse` | oracle | `domain` imports `adapters` while `adapters/` does not exist |
| `v2_contracts_sqlx` | oracle | `sqlx` imported in `contracts/`: 4 findings (purity ×2, storage location, external crate) |
| `v3_contracts_row` | oracle | Driver `Row` type in `contracts/` |
| `v4_dep_denied` | oracle | `sha2` in dev-dependencies |
| `v6_missing_src` | oracle | `crates/octog-core/src` absent |
| `v7_storage_misuse` | oracle | `sqlx` under `adapters/engines/` |
| `v8_unknown_layer` | oracle | Unregistered layer directory |
| `v9_word_boundary` | oracle | `sqlx_code`, `_sqlx`, `Row<T>` in `contracts/`: only `Row` is reported |
| `v10_strings_stripped` | oracle | Forbidden name inside a cooked string: not a violation |
| `v11_slash_in_string` | spec | `//` inside a string followed by `use sqlx::Pool;` on the same line: 3 findings |
| `v12_inline_layer_path` | spec | `crate::adapters::…` written in an expression, no `use` statement |
| `v13_super_escape` | spec | `super::super::adapters` from `domain/nested/mod.rs` |
| `v14_bootstrap_wiring` | spec | `bootstrap/config.rs` wires an adapter: rejected |
| `v15_contracts_inline_dep` | spec | `serde_json::…` reached through an inline path in `contracts/` |
| `v16_raw_string` | spec | Raw literal with `##` containing a quote and a forbidden name: not scanned |
| `v17_nested_block_comment` | spec | `crate::adapters` between an inner and the outer comment terminator |
| `v18_raw_identifier` | spec | `crate::r#adapters::storage` — a raw identifier is the same dependency as `crate::adapters` |
| `v19_second_crate` | spec | A second product crate whose `domain/` imports `sqlx` and whose manifest declares `sha2`: both are found |
| `v20_inline_mod_super` | spec | `super::super::adapters` inside `mod nested { … }` stays in `domain` (not reported), while a real `crate::adapters` in a sibling file is (1 finding, not 2) |
| `v21_crate_root_inline_mod` | spec | `src/lib.rs` holds `mod outer { mod inner { … } }`: the chain now reaches `crate::adapters`, a reverse dependency from the root layer that the file-path-only reading skipped |
| `v22_macro_mod_def_site` | spec | A `mod` declared inside `macro_rules!` in `lib.rs` is not resolved at its definition site (1 finding from the real violation in `domain/`, not 2) |
| `v23_unicode_mod_name` | spec | `mod λόγος { … }` adds a level like any other module, so the block's `super` chain stays in `domain` (1 finding, not 2) |
| `v24_brace_group` | spec | A reverse dependency hidden in `crate::{contracts::Track, adapters::storage}`: the group is expanded and `adapters` is found |
| `v25_self_path` | spec | `use self::adapters::storage;` in `src/lib.rs` is `crate::adapters` and is reported; the same spelling inside `domain/mod.rs` stays in `domain` |
| `v26_root_glob` | spec | `use crate::{*};` has no first segment; it expands to every registered product layer, so the root layer is reported against `domain`, `kernel`, `runtime` and `adapters` |
| `v27_crate_alias` | spec | `use crate as k;` then `k::adapters::storage` in `domain/`: the alias is the crate root, so the reverse dependency is reported |
| `v28_phase1_allowlist` | spec | Root manifest declares `phase = 1`: `agent-client-protocol` and `reqwest` (Phase 1, spec §15.2) pass, summary names Phase 1 |
| `v29_phase1_denied` | spec | `phase = 1` with `rmcp` (Phase 2): rejected as outside the Phase 1 allowlist |
| `v30_phase_undefined` | spec | `phase = 255`, outside the phases defined by spec §16: `exit 1` lists the defined phases |
| `v31_phase_not_integer` | spec | `phase = "one"`: `exit 1` on the type instead of silently reading Phase 0 |
| `v32_target_dep_denied` | spec | `[target.'cfg(unix)'.dependencies]` with `sqlx` under `phase = 1`: rejected, and the diagnostic names the target |
| `v33_target_dev_dep_denied` | spec | `[target.'cfg(unix)'.dev-dependencies]` with `sha2` under `phase = 1`: rejected as a target-conditional dev-dependency |
| `v34_build_dep_denied` | spec | `[build-dependencies]` with `sha2` under `phase = 1`: rejected, because a build script is compiled with the crate |
| `v35_phase_undeclared` | spec | No `[workspace.metadata.octog]` table at all, with `reqwest` (Phase 1) declared: the gate falls back to Phase 0 and rejects it |
| `v36_phase4_allowlist` | spec | Root manifest declares `phase = 4`: `sqlx`, `sha2` and the still-used `getrandom` pass, summary names Phase 4 |
| `v37_phase4_denied` | spec | `phase = 4` with `axum` (Phase 6): rejected as outside the Phase 4 allowlist |
| `v38_phase3_getrandom` | spec | Root manifest declares `phase = 3` and the crate declares `getrandom`: the Phase 2 dependency remains allowed in the cumulative Phase 3 row |
| `v39_phase6_allowlist` | spec | Root manifest declares `phase = 6`: the Phase 6 dependency `axum` and prior cumulative dependencies pass, summary names Phase 6 |
| `v40_phase6_denied` | spec | `phase = 6` with `tower`: rejected as outside the Phase 6 allowlist even though it is a common Axum-adjacent dependency |
| `v41_phase7_allowlist` | spec | Root manifest declares `phase = 7`: the Phase 7 dependency `cargo-nextest` and prior cumulative dependencies pass, summary names Phase 7 |
| `v42_phase7_denied` | spec | `phase = 7` with `tracing-subscriber`: rejected as outside the Phase 7 allowlist |
| `v43_phase8_allowlist` | spec | Root manifest declares `phase = 8`: the cumulative Phase 7 set remains allowed and the summary names Phase 8 |
| `v44_phase8_denied` | spec | `phase = 8` with `tracing-subscriber`: rejected as outside the Phase 8 allowlist |
| `v45_phase9_allowlist` | spec | Root manifest declares `phase = 9`: the cumulative Phase 8 set remains allowed and the summary names Phase 9 |
| `v46_phase9_denied` | spec | `phase = 9` with `tracing-subscriber`: rejected as outside the Phase 9 allowlist |
| `v47_phase17_allowlist` | spec | Root manifest declares `phase = 17`: the cumulative Phase 9 set remains allowed and the summary names Phase 17 |
| `v48_phase17_denied` | spec | `phase = 17` with `tracing-subscriber`: rejected as outside the Phase 17 allowlist |
| `v49_phase18_allowlist` | spec | Root manifest declares `phase = 18`: Phase 18 reuses the cumulative Phase 17 set without new dependencies and the summary names Phase 18 |
| `v50_phase18_denied` | spec | `phase = 18` with `tracing-subscriber`: rejected as outside the Phase 18 allowlist |
| `v51_phase19_allowlist` | spec | Root manifest declares `phase = 19`: the cumulative Phase 19 set plus the Windows-only `cap-primitives` dependency from RFC 0229 A3 is allowed |
| `v52_phase19_denied` | spec | `phase = 19` with `tracing-subscriber`: rejected as outside the cumulative Phase 19 allowlist |
| `v53_phase19_windows_only_denied` | spec | `phase = 19` with `cap-primitives` in unconditional, Unix-target and build-dependency tables: only `[target.'cfg(windows)'.dependencies]` is allowed |
| `v54_phase19_cap_std_denied` | spec | `phase = 19` with `cap-std`: rejected because A3 selects only `cap-primitives` as the audited Windows abstraction |
| `v55_phase21_allowlist` | spec | Root manifest declares `phase = 21`: Phase 21 introduces no dependency, so the cumulative set is identical to Phase 19 (including the Windows-only `cap-primitives`) |
| `v56_phase21_denied` | spec | `phase = 21` with `tracing-subscriber`: rejected as outside the cumulative Phase 21 allowlist |
| `v57_phase22_allowlist` | spec | `phase = 22` with `crates/octog-supervisor` declaring the full R1 set (`tokio`, `tokio-util`, `serde`, `serde_json`, `thiserror`, `anyhow`, `tracing`, `reqwest`, `getrandom`; dev `serde_json`, `tempfile`, `tokio`): passes, and the summary names Phase 22 |
| `v58_supervisor_depends_on_core_denied` | spec | The root package `octog` is the business Runtime and `crates/octog-supervisor` depends on it: denied once, naming the edge and rule R2 (RFC 0269 §11) |
| `v59_core_depends_on_supervisor_denied` | spec | `octog-core` depends on `octog-supervisor`: denied once, naming the edge and rule R3 (RFC 0269 §11) |
| `v60_supervisor_storage_dep_denied` | spec | `octog-supervisor` depends on `sqlx`, `rmcp` and `axum`: each denied under rule R4 (RFC 0269 §11), one finding per dependency |
| `v61_root_package_layer_denied` | spec | A root manifest with a `[package]` table is a product crate: `src/domain/` importing `crate::runtime` is reported as a layer violation under the root `src/` path (RFC 0291 §5) |
| `v62_root_package_missing_src` | spec | A root package without `src/` fails with `source directory not found: src` instead of being skipped as "not a crate" (RFC 0291 §5) |
| `v63_spec_drift_sandbox_and_channels` | spec | Spec §3.1 lists `src/adapters/sandbox/` and `src/adapters/channels/` while the tree has `sandbox.rs` and no `channels/`: both are reported with spec line numbers and actual paths |
| `v64_spec_file_declared_but_directory` | spec | Spec §3.1 declares `src/contracts/models.rs` as a file while the tree has it as a directory: type mismatch is reported |
| `v65_spec_planned_paths_skipped` | spec | Spec §3.1 entries marked `[planned]` are skipped and counted in the pass output |
| `v66_spec_file_missing` | spec | A checkout without `docs/PROJECT_SPEC.md` fails closed (`spec file not found`) |
| `v67_unlisted_actual_adapter_dir` | spec | An actual directory under `src/adapters/` that is absent from both spec §3.1 and the reverse-scope allowlist fails |
| `v68_listed_actual_adapter_dir` | spec | The same actual directory listed in spec §3.1 passes even though it is absent from the reverse-scope allowlist |
| `v69_adapter_scope_stops_at_mod_rs` | spec | An actual `src/adapters/tests/` directory after the `mod.rs` entry fails when absent from spec §3.1 |
| `v70_phase23_allowlist` | spec | Root manifest declares `phase = 23` and `octog-core` depends on `yaml_serde = "=0.10.7"` on top of the Phase 19–22 cumulative set: passes, and the summary names Phase 23 |
| `v71_phase23_yaml_serde_before_phase23_denied` | spec | Root manifest declares `phase = 22` and `octog-core` depends on `yaml_serde`: rejected as outside the Phase 22 allowlist, which pins that the dependency is authorised only from Phase 23 (RFC 0006 §3.2: `phase`, `PHASE_SCOPES` and fixtures land in the same PR) |
| `v72_supervisor_yaml_serde_allowed` | spec | `phase = 23` with `crates/octog-supervisor` declaring the full R1 set plus `yaml_serde = "=0.10.7"`, the unified configuration parser: passes, which pins that the R1 allow-list gained exactly this crate (RFC 0269 §4b YAML amendment) |
| `v73_supervisor_unlisted_dep_denied` | spec | The same Supervisor manifest additionally declares `toml = "0.8"`: denied under rule R1 (RFC 0269 §11), which pins that the allow-list stayed closed around the added parser |
| `v74_phase_numbered_type_denied` | AGENTS.md | `crates/octog-core` declares `struct Phase23BackgroundRunner`, `fn P21CLaunch`, `struct Phase23` and `struct Phase23runner`: four findings with `file:line` and the identifier, which pins that a roadmap milestone is denied in `struct`/`enum`/`trait`/`type`/`fn`/`const`/`static` names in every product crate, with or without a suffix (the pattern #110 removed; bare `Phase23` was a review finding on #111) |
| `v75_milestone_suffix_and_tools_ignored` | AGENTS.md | `PhaseScope`, `RunnerPhase23`, `P2pSocket`, `enum Phase`, `PHASE23`, `phase_run`, a doc comment, a `//` comment, a string literal and a phase-free file under `tools/`: passes, which pins that only a leading milestone counts, masked text is not read, and `tools/` is not a product crate |

## Deltas from the oracle

The port keeps the oracle's rules, message wording and finding order, and deliberately differs in
thirteen places. Each difference is pinned by a case, so reverting one breaks the corpus:

1. **One-pass lexing.** The oracle removed line comments before string literals, so a `//` inside
   a string truncated the line. Code after such a string became invisible (`v11` used to pass
   with exit 0; the SQLite path in `contracts/` was never reported). The port scans once and masks
   each literal as it is entered.
2. **Raw literals with several `#`.** The oracle's `r?#?"…"` pattern did not match `r##"…"##`
   wholesale: for a literal containing a quote it masked only up to the first quote, leaving the
   rest as code. `v16` would have been a false positive.
3. **Nested block comments.** Rust allows `/* /* */ */`; only the port honours the nesting, so the
   reference in `v17` stays inside the comment.
4. **Layer references beyond `use`.** The oracle only read `use` statements. Inline paths
   (`v12`), `super` chains (`v13`) and the composition-root restriction (`v14`, `c1`) are checked
   here; the first three would have passed silently before.
5. **Raw identifiers.** `crate::r#adapters` is a legal spelling of `crate::adapters`. Parsing
   stopped at `#` and read the segment `r`, which is no layer, so the dependency vanished (`v18`).
   Raw identifiers are now normalised before the layer is resolved.
6. **Scan scope.** The oracle scanned `crates/octog-core/src` and read that one manifest. A second
   product crate was therefore outside every check, with no warning: `v19` keeps both its
   dependency and its storage-driver violation visible. Crates are now discovered from `crates/`.
7. **Inline `mod` blocks.** `super` is counted from where it is written, so a `mod name { … }` block
   adds a level. Two consequences, in opposite directions, both pinned:

   - removed false positive: reading only the file path popped one level too many and reported a
     dependency on `adapters` that was really the current layer (`v20`);
   - added detection: in `src/lib.rs` / `src/main.rs` the module path is empty, so the old reading
     skipped every `super` chain (`pops > module.len()` with `len == 0`) and never reported a
     reverse dependency from the root layer. With blocks counted, `v21` is reachable and reported.

   A chain long enough to touch the crate root is otherwise caught under either reading, because
   every `super` token in a chain is also parsed as its own head.
8. **Macro token trees.** A `mod` inside `macro_rules!` is a module where the macro is expanded, not
   where it is written, and a `super` / `self` there resolves against the expansion site. Treating the
   definition site as the module path invented a root-layer dependency for `v22`; such chains are now
   unjudged. `crate::` paths inside a macro body are still judged, because they resolve the same way
   wherever the expansion happens. This is a deliberate coverage gap: the gate does not expand
   macros, so it cannot know the call site.
9. **Unicode module names.** Rust identifiers are Unicode. Reading module names as ASCII dropped
   `mod λόγος { … }` from the module path and reported an invented dependency (`v23`).
10. **`self` paths.** The oracle and the first Rust port only recognised `crate`, the crate's own
    name and `super`; `self` fell through and the dependency vanished. `self::…` now resolves
    against the module where it is written (`v25`). Inside a macro token tree it stays unjudged,
    because the expansion site decides the module.
11. **Root globs.** A bare `*` after a root (`crate::*`, `self::*`, `super::*`, and `{*}` groups)
    has no first segment and used to produce no reference. It now expands to the module it globs:
    the crate root yields every registered product layer (`v26`), a layer's own module yields that
    layer, and an inline `mod` under the crate root stays in the root layer. `crate::*` is still
    judged inside a macro; `self` / `super` token trees are not.
12. **Root aliases.** `use crate as k;` — and `extern crate self as k;`, `use crate::{self as k}`,
    `pub use crate as k;` — rename a path root. `k` is not a built-in root, so `k::adapters::…`
    resolved to nothing and a legal spelling of the violation was cheaper than the plain one
    (`v27`). Aliases now resolve like the root they name: a crate alias is the crate root (`k::*`
    expands to every registered layer), a `self` / `super` alias is the module written at the
    `use`. Scope is approximated per file — visible throughout the file, including sibling inline
    `mod` blocks — which can only add a finding. A same-named mention after `::` stays a path
    segment (`crate::k::adapters` is not `crate::adapters`).
13. **Phase-scoped dependency allowlist.** The oracle (and the first port) had one hard-coded
    Phase 0 list, so introducing the next phase's dependency would either fail the gate or force
    the list to be widened for every phase at once. The current phase is now declared by
    `[workspace.metadata.octog] phase` in the root manifest and selects one cumulative row of
    `PHASE_SCOPES`; a missing key stays at Phase 0, and a non-integer or undefined phase is an
    error. `v28`–`v31` pin the four behaviours (allowed, denied, undefined, non-integer).
14. **Dependency-table coverage.** The phase check read only `[dependencies]` and
    `[dev-dependencies]`, so a crate declared under `[target.<spec>]` or `[build-dependencies]`
    was compiled into the product while the gate reported success — the live instance was
    `rustix` under `[target.'cfg(unix)'.dependencies]`. All four tables are now read and judged
    against the same rows, and the diagnostic names the target when the table is conditional.
    `[workspace.dependencies]` stays out of scope by design: a version declared at the workspace
    root is not a dependency of any product crate until that crate lists it, which is where this
    check sees it. `v32`–`v35` pin a target dependency, a target dev-dependency, a build
    dependency and the undeclared-phase fallback.

Two smaller consequences:

- `v8`'s recorded message ended with `; register it in LAYER_DEPS in check_architecture.py`. That
  file no longer exists, so the trailing ` in check_architecture.py` was dropped from the
  expectation instead of being normalised away at comparison time.
- The summary line counts **unique `(file, dependency layer)` pairs**, not the number of `use`
  statements. Both `c0_pass` and every other oracle case keep the same count; the rule only
  differs when a file mentions one layer several times.

## Test isolation fixtures

`tests/isolation_fixtures/` is the regression corpus for `octog-test-isolation` (spec §3.3),
compared byte for byte by `tests/isolation_corpus.rs` at library and binary level:

- `p1_clean_sqlite_with_tempdir`: SQLite test with `TempDir` passes;
- `p2_clean_crates_worktree_with_tempdir`: worktree test under `crates/*/tests/` with `tempfile` passes;
- `f1_default_data_dir`: `~/.octog/...` literal fails TI-1 with file and line;
- `f2_sqlite_without_tempdir`: SQLite usage without `tempfile::TempDir` fails TI-2 with file and line;
- `f3_home_api`: `std::env::home_dir()` fails TI-1 with file and line;
- `f4_home_env`: `std::env::var("HOME")` fails TI-1 with file and line;
- `f5_home_env_in_comment`: the same call mentioned only in a comment passes;
- `f6_home_env_after_unicode_comment`: a real call preceded by a multi-byte comment is still reported.

## Negative controls

Each check was disabled in turn and the corpus had to fail. Results, produced by editing
`src/lib.rs`, running `cargo test -p octog-archcheck --test fixtures_corpus`, and restoring:

| Mutation | Case that fails |
| --- | --- |
| Read layer references only from `use` statements | `v12_inline_layer_path` (exit 1 → 0) |
| Drop the keyword's own level in `super` resolution | `v13_super_escape` (panic in path resolution) |
| Allow adapter wiring in every bootstrap file | `v14_bootstrap_wiring` (exit 1 → 0) |
| Stop recognising raw literals | `v16_raw_string` (exit 0 → 1) |
| Treat the first `*/` as the end of a block comment | `v17_nested_block_comment` (exit 0 → 1) |
| Strip line comments before literals, as the oracle did | `v11_slash_in_string` (exit 1 → 0) |
| Read no paths at all | `c0_pass` (edge count 2 → 0) |
| Stop stripping the `r#` prefix in path segments | `v18_raw_identifier` (exit 1 → 0) |
| Discover only `crates/octog-core` | `v19_second_crate` (exit 1 → 0) |
| Resolve `super` against the file path instead of the enclosing inline `mod` | `v20_inline_mod_super` (1 finding → 2) |
| Skip inline blocks entirely, i.e. the old file-path reading | `v21_crate_root_inline_mod` (exit 1 → 0) |
| Parse `mod` inside macro token trees as a module at the definition site | `v22_macro_mod_def_site` (1 finding → 2) |
| Read module names as ASCII only | `v23_unicode_mod_name` (1 finding → 2) |
| Ignore brace groups in a path root | `v24_brace_group` (exit 1 → 0) |
| Treat `self` as an unrecognised root | `v25_self_path` (exit 1 → 0) |
| Drop a bare root glob | `v26_root_glob` (exit 1 → 0) |
| Stop collecting `use … as …` root aliases | `v27_crate_alias` (exit 1 → 0) |
| Read the phase as a constant instead of from the root manifest | `v28_phase1_allowlist` (exit 0 → 1) |
| Fall back to Phase 0 for a phase the plan does not define | `v30_phase_undefined` (exit 1 → 0) |
| Coerce a non-integer `phase` to the default | `v31_phase_not_integer` (exit 1 → 0) |
| Drop `getrandom` from the Phase 4 row | `v36_phase4_allowlist` (exit 0 → 1) |
| Allow every declared dependency in Phase 4 | `v37_phase4_denied` (exit 1 → 0) |
| Read only `[dependencies]` / `[dev-dependencies]`, as before | `v32_target_dep_denied` (exit 1 → 0) |
| Skip `[target.<spec>.dev-dependencies]` | `v33_target_dev_dep_denied` (exit 1 → 0) |
| Skip `[build-dependencies]` | `v34_build_dep_denied` (exit 1 → 0) |
| Fall back to the newest phase row when `phase` is absent | `v35_phase_undeclared` (exit 1 → 0) |
| Drop `getrandom` from the Phase 3 cumulative row | `v38_phase3_getrandom` (exit 0 → 1) |
| Drop `axum` from the Phase 6 row | `v39_phase6_allowlist` (exit 0 → 1) |
| Add `tower` to the Phase 6 row without a spec dependency entry | `v40_phase6_denied` (exit 1 → 0) |
| Drop `cargo-nextest` from the Phase 7 row | `v41_phase7_allowlist` (exit 0 → 1) |
| Add `tracing-subscriber` to Phase 7 without a spec dependency entry | `v42_phase7_denied` (exit 1 → 0) |
| Drop `cargo-nextest` from the Phase 8 row | `v43_phase8_allowlist` (exit 0 → 1) |
| Add `tracing-subscriber` to Phase 8 without a spec dependency entry | `v44_phase8_denied` (exit 1 → 0) |
| Drop the Phase 18 row, so `phase = 18` becomes an undefined phase | `v49_phase18_allowlist` (exit 0 → 1) |
| Add `tracing-subscriber` to Phase 18 without a spec dependency entry | `v50_phase18_denied` (exit 1 → 0) |
| Drop the Phase 19 row, so `phase = 19` becomes an undefined phase | `v51_phase19_allowlist` (exit 0 → 1) |
| Add `tracing-subscriber` to Phase 19 without a spec dependency entry | `v52_phase19_denied` (exit 1 → 0) |
| Drop `cap-primitives` from Phase 19 or allow it outside the Windows normal-dependency table | `v51_phase19_allowlist` (exit 0 → 1) or `v53_phase19_windows_only_denied` (exit 1 → 0) |
| Add `cap-std` to Phase 19 without a spec dependency entry | `v54_phase19_cap_std_denied` (exit 1 → 0) |
| Drop the Phase 21 row, so `phase = 21` becomes an undefined phase | `v55_phase21_allowlist` (exit 0 → 1) |
| Add `tracing-subscriber` to Phase 21 without a spec dependency entry | `v56_phase21_denied` (exit 1 → 0) |
| Drop the Phase 22 row, so `phase = 22` becomes an undefined phase | `v57_phase22_allowlist` (exit 0 → 1) and `v30_phase_undefined` (the allowed-phase list loses `22`) |
| Drop the Phase 23 row, or add `yaml_serde` to the Phase 22 row instead | `v70_phase23_allowlist` (exit 0 → 1) and `v30_phase_undefined` (the allowed-phase list loses `23`); in the second case `v71_phase23_yaml_serde_before_phase23_denied` drops its `yaml_serde` finding (exit stays 1 on `tracing-subscriber`, stderr differs) |
| Let the Supervisor declare a crate outside the R1 allow-list, or judge its manifest by the phase row instead | `v57_phase22_allowlist` stays green while `v58`–`v60` double their findings (stderr differs); the R1 unit test `supervisor_dependency_outside_r1_is_denied` fails |
| Drop `yaml_serde` from the R1 allow-list | `v72_supervisor_yaml_serde_allowed` (exit 0 → 1, one R1 finding) |
| Widen the R1 allow-list beyond `yaml_serde` | `v73_supervisor_unlisted_dep_denied` (exit 1 → 0) |
| Remove `octog-core` from the R2 list (or stop resolving `package =` renames) | `v58_supervisor_depends_on_core_denied` (exit 1 → 0, or the finding changes to the R1 wording) |
| Stop reporting the reverse edge from another product crate | `v59_core_depends_on_supervisor_denied` (exit 1 → 0) |
| Remove `sqlx`, `rmcp` or `axum` from the R4 list | `v60_supervisor_storage_dep_denied` (one finding becomes R1 wording, or the count drops) |
| Discover product crates only under `crates/` and skip a root `[package]` manifest | `v61_root_package_layer_denied` (exit 1 → 0) and `v58_supervisor_depends_on_core_denied` (exit 1 → 0) |
| Treat a root package without `src/` as "no crate" instead of a failure | `v62_root_package_missing_src` (stderr changes to `no product crate found`, exit code stays 1) |
| Always use the newest phase's allowlist instead of the declared one | `v19_second_crate` (stderr differs: `sha2` becomes allowed; the whole corpus unravels from there) |
| Skip the spec §3.1 path existence check | `v63_spec_drift_sandbox_and_channels` (exit 1 → 0) |
| Skip the spec §3.1 type check | `v64_spec_file_declared_but_directory` (exit 1 → 0) |
| Stop honouring the `[planned]` marker | `v65_spec_planned_paths_skipped` (exit 0 → 1) |
| Treat a missing spec file as "nothing to check" | `v66_spec_file_missing` (exit 1 → 0) |
| Skip the reverse adapter-directory check | `v67_unlisted_actual_adapter_dir` (exit 1 → 0) and `v68_listed_actual_adapter_dir` (exit 0 → 1) |
| Stop recognising `HOME` / `USERPROFILE` string arguments to `env::var` / `env::var_os` | `f4_home_env` (exit 1 → 0) |
| Fail to close the reverse adapter scope at `src/adapters/mod.rs` | `v69_adapter_scope_stops_at_mod_rs` (exit 1 → 0) |
| Scan raw source for `HOME` environment arguments without masking comments | `f5_home_env_in_comment` (exit 0 → 1) |
| Collapse multi-byte characters to one masked byte | `f6_home_env_after_unicode_comment` (exit 1 → 0 or panic) |
| Drop the milestone-identifier check | `v74_phase_numbered_type_denied` (exit 1 → 0) |
| Require an upper-case suffix after `Phase<digits>` (the first #111 regex) | `v74_phase_numbered_type_denied` (4 findings → 2; stderr differs) |
| Feed the milestone check raw text instead of the masked code | `v75_milestone_suffix_and_tools_ignored` (exit 0 → 1: the `//` comment is reported) |

Unit tests in `src/lib.rs` carry the same controls at function level: literal forms,
`super` chains, inline `mod` resolution, macro token trees, Unicode module names, brace-group
expansion, `self` paths, root globs, root aliases, the composition-root split, the inline-path
scan and word boundaries.

## Why the tests need no Python

Expectations are committed artefacts, so `cargo test -p octog-archcheck` runs on a machine with
no interpreter. Re-recording is a maintainer action and requires Python 3.11+ (the oracle used
`tomllib`); the oracle stays recoverable from git history.

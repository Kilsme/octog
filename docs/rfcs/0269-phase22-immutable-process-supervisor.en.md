---
title: "RFC 0269: Phase 22 — Immutable Process Supervisor and Single Bounded Rollback"
description: "Phase 22 proposal: a process supervisor independent of the business Runtime — a boot identity per process start, a bounded startup probe, redirect rejection, exit classification, an explicit stable anchor, at most one controlled version rollback when every safety condition is provable, and isolation rules enforced by archcheck."
---

[简体中文](0269-phase22-immutable-process-supervisor.md) | English

- Proposal Name: `phase22_immutable_process_supervisor`
- Start Date: 2026-12-20
- RFC PR: [octog/octog#281](https://github.com/octog/octog/pull/281)
- Tracking Issue: [octog/octog#222](https://github.com/octog/octog/issues/222)

# Summary

Phase 22 adds a standalone product crate `crates/octog-supervisor` (library + binary
`octog-supervisor`) that does exactly one thing: it starts the octog service process, proves with a
**bounded** startup probe that "the process behind this port is the one started now, at the expected
commit", and — when the new version is unhealthy and every safety condition is **provably** met —
performs **at most one** controlled rollback (`git reset --hard <anchor.commit>` → one rebuild → one
restart). When any condition cannot be proven it stops, emits sanitized diagnostics and asks for a
human.

Three fixed boundaries:

- **Identity facts** come from octog: a 128-bit random boot identity per process start,
  `/healthz` returns `{status, version, commit, boot_id}`, and `commit` comes from the build-time
  environment variable `OCTOG_COMMIT`.
- **Decisions** are pure functions: probe budget, exit classification, rollback eligibility, the
  single-use counters and diagnostic sanitization are table-testable in `decision.rs`; processes, Git
  and HTTP stay behind adapters.
- **Isolation** is enforced by archcheck: the Supervisor depends on neither octog, storage,
  engines, MCP nor model SDKs; no product crate depends on the Supervisor; Core can never modify a
  Supervisor path.

This RFC introduces no new dependency and does not change the dependency set of the root
`Cargo.toml`. Implementation is split into P22-B (crate skeleton, isolation gate and identity facts,
#278), P22-C (decision core, #279) and P22-D (binary, rollback execution and closeout, #280).

# Context

Spec §2.1 states that the Process Supervisor and the Task Watchdog are two components; §14 states
that Core must not modify the Supervisor's policy, stable anchor or rollback records; §16 Phase 22 and
§17.22 fix the deliverables and the minimum test matrix. This document turns those items into an
implementable, testable contract.

Code facts when this RFC was written (`main@2b4be09`, Phase 21 accepted). Items that P22-B
changed are marked; they are kept as the "before" state the three risks below refer to.

- `src/adapters/http/health_api.rs`: `/healthz` returns the plain text `ok`,
  `/readyz` returns `{ready: true|false}`. Neither proves which process or which commit is behind
  the port.
- `src/main.rs`: startup writes one `octog starting (Phase 7 service lifecycle)`
  log line carrying `version` and `bind`, with no process identity.
- `src/contracts/evolution_core.rs`: `FORBIDDEN_CORE_PATHS` already reserves
  `crates/octog-supervisor` and the archcheck fixture prefixes `v57_` / `v58_` / `v59_` / `v6`
  as permanently forbidden paths.
- `src/runtime/watchdog.rs`: `TaskWatchdog` only moves Tasks to `Failed` on
  timeout.
- octog has no dedicated data-directory lease exit code and no `build.rs`; every startup
  error ends with exit code 1. (Changed by P22-B: exit codes 2/3/4 per §4a, and `build.rs`
  declares `cargo:rerun-if-env-changed=OCTOG_COMMIT` per §1.)
- Root `Cargo.toml` has `phase = 21`; `tools/archcheck`'s `PHASE_SCOPES` is implemented up to
  Phase 21. (Since raised: see `phase` in the root `Cargo.toml`.)

Three open risks without this contract:

1. **Old-process false liveness**: after spawn an old process grabs the port and answers, or the
   child is not the expected build; `/healthz` still returns 200 and a deployment script treats
   "someone answers on the port" as "the new version is healthy". The plain text `ok` cannot
   tell either case apart from the real new process.
2. **Rollback loop**: unhealthy → rollback → rebuild → still unhealthy → rollback again, until the
   disk fills or the user's uncommitted work is wiped along the way.
3. **A supervisor that grants itself authority**: if the Supervisor could depend on the business
   Runtime, a Core path or the Runtime's configuration could rewrite its own policy.

# Goals / Non-goals

## Goals

- A unique boot identity per process start; the health response proves liveness, version, commit and
  boot identity together.
- A bounded startup probe: fixed deadline, fixed interval, per-request timeout; redirects are
  explicitly forbidden; any 3xx counts as a rejection.
- An exit classification table that states for every class whether it can trigger a rollback; port
  occupied, lease conflict, configuration error, spawn failure and child exit codes **never** do.
- The stable anchor is an explicit file in the data directory, written only by an operator action
  after the service is proven healthy; the Supervisor never generates it.
- Rollback eligibility: anchor valid, `HEAD == anchor.first_parent`, `anchor.commit == HEAD^`,
  clean worktree, checkout inside the configured managed root; any miss is a `Stop` with the
  reason and no reset at all.
- Rollback execution: `git reset --hard <anchor.commit>` only inside the managed checkout, never
  `clean`, never touching another repository; then exactly one rebuild (injecting `OCTOG_COMMIT`)
  and one restart.
- Budget: at most one rollback, one rebuild and one restart per Supervisor run; no second decision;
  no restart loop.
- Diagnostics carry only categories, counts, commit ids and durations; never environment values,
  tokens, prompts, model output or absolute user paths.
- A clear separation from TaskWatchdog; archcheck isolation rules and negative fixtures fixed well
  enough to be implemented in P22-B.

## Non-goals

- Not a replacement for the deployment platform's process manager (systemd, container orchestration
  and so on); the Supervisor is one bounded run, not a daemon.
- Does not modify Task/Operation facts, replays no side effect, writes nothing to the Runtime
  database.
- No automatic merge, no automatic anchor writing, no multi-step rollback (back to "the previous
  stable", not "any point in history").
- No new dependencies beyond `yaml_serde`; nothing beyond Phase 22. The parser is the same exact
  pin the root package uses (`=0.10.7`); see the §4b implementation-time amendment.

# Detailed design

## 1. Boot identity and the health response

- **Boot identity**: on every process start octog draws 128 random bits with `getrandom`,
  renders them as 32 lowercase hex characters and keeps them constant for the process lifetime;
  this is `BOOT_ID`. It is never persisted and goes nowhere except logs.
- **Build commit**: `commit` comes from the compile-time environment variable `OCTOG_COMMIT`
  (`option_env!`) and is the literal `unknown` when absent; a value that is present but not 40
  lowercase hex characters (a short SHA, suffixed `git describe` output, surrounding whitespace)
  is likewise `unknown` (validated by P22-B). The Supervisor treats `unknown` as
  **unprovable**: no anchor is written, nothing is judged healthy, no rollback (see E0 in §6).
  - Implementation constraint (P22-B): `option_env!` does not trigger a rebuild when the variable
    changes, so octog must add a `build.rs` declaring
    `cargo:rerun-if-env-changed=OCTOG_COMMIT`; otherwise the binary rebuilt after a rollback may
    still embed the old commit.
- **`/healthz`**: `200` + JSON `{"status":"ok","version":"<VERSION>","commit":"<40-hex|unknown>","boot_id":"<32-hex>"}`.
  It proves only that the process can execute a route and report its identity, not that storage is
  available.
- **`/readyz`**: unchanged (`{ready: true|false}`, `503` on storage failure). The Supervisor does not
  use `/readyz` as a rollback input; readiness is the Runtime's own concern.
- **Startup log**: the existing `octog starting` line in `main.rs` gains a `boot_id` field; logs
  still carry no credentials or prompts.
- **Passing it to the child**: the Supervisor passes the boot identity it expects through exactly
  **one** allow-listed environment variable, `OCTOG_BOOT_ID`. octog's rule: if
  `OCTOG_BOOT_ID` is present at startup and is 32 hex characters, it becomes `BOOT_ID` (nothing is
  generated); otherwise one is generated. The Supervisor therefore knows which id this start must
  report, while an old process reports its own.
  - The child environment is still `env_clear()` + an explicit allow-list (AGENTS.md invariant 8);
    the Supervisor only additionally allows `OCTOG_BOOT_ID`, plus `OCTOG_COMMIT` during a rebuild.

## 2. Bounded startup probe

| Parameter | Key | Default | Meaning |
|---|---|---|---|
| Deadline | `probe.deadline_millis` | 60000 | Total budget from spawn to giving up |
| Interval | `probe.interval_millis` | 500 | Wait between two probes |
| Per-request timeout | `probe.request_timeout_millis` | 2000 | Upper bound of one HTTP request |

The probe URL is `http://<bind host:port>/healthz`; `bind` comes from the Supervisor's own
configuration and must equal the `service.bind` the child is configured with (the Supervisor checks
the two are equal; a mismatch is a `ConfigError`).

**Healthy** if and only if one request satisfies all of:

1. HTTP status `200` (not a 3xx, not another 2xx code);
2. the body is valid JSON and the four fields `status`, `version`, `commit` and `boot_id` are present;
3. `commit` equals the commit expected for this start (first start = the managed checkout's `HEAD`
   read by the Supervisor with `git rev-parse HEAD`; restart after rollback = `anchor.commit`);
4. `boot_id` equals the `OCTOG_BOOT_ID` the Supervisor passed to the child.

No healthy response by the deadline → `UnhealthyTimeout`. The child exits before the deadline →
classified per section 4. Cancellation (Ctrl-C / `CancellationToken`) → the whole child process tree
is terminated (Windows `taskkill /T /F`), the diagnostics record `Cancelled`, and no rollback
decision is made.

**`run` and `anchor` use different health definitions**: the four conditions of this section apply
only to `run` (which knows the expected `boot_id` and `commit`). The `anchor` sub-command has no
expected boot identity; its health definition is the weaker form in §5: HTTP 200 + valid JSON +
`commit` is 40 hex characters + `boot_id` is 32 hex characters, without comparing `boot_id`.

**`run` precondition**: the spawned binary was built from the managed checkout's current `HEAD`.
If the checkout advanced without a rebuild, the child reports the old commit, the result is
`BootMismatch` and (when eligible) one rollback — the intended conservative outcome, not a defect.

## 3. Redirect rejection

The probe client explicitly builds a `reqwest::Client` with `redirect::Policy::none()`. Any `3xx`
response — whatever its `Location` — is classified `RedirectRejected`: not followed, not retried,
not treated as healthy. Reason: a process that redirects `/healthz` elsewhere cannot prove it is the
process started this time, and following the redirect would turn the Supervisor's identity check
into a request to an arbitrary address.

## 4. Exit classification

Classification is the pure function `classify(probe_outcome, child_exit, expected) -> Verdict`.

| Class | Trigger | Can trigger a rollback |
|---|---|---|
| `Healthy` | All four conditions of section 2 hold | No (run succeeded, Supervisor exits 0) |
| `UnhealthyBootMismatch` | **After spawn**, HTTP `200` and valid JSON, but `boot_id` ≠ expected, or `commit` ≠ expected: an old process took the port after the pre-check, or the child is not the expected build. When the observed `commit` is `unknown` the class is still `BootMismatch`, but eligibility **stops immediately** at E0 with `CommitUnknown` and never rolls back (§6) | **Yes**, except when the observed `commit == unknown` (the only class that enters rollback eligibility) |
| `UnhealthyTimeout` | No healthy response by the deadline, child still running | **No** — terminate the child tree, then `Stop` (see below) |
| `RedirectRejected` | Any `3xx` | No |
| `PortOccupied` | (a) The child exits with the bind-failure exit code 4 (§4a); or (b) in the port pre-check **before** spawn, the port is already answered by some process whose `boot_id` ≠ this run's `OCTOG_BOOT_ID` (including an answer that is not valid health JSON) | No |
| `LeaseConflict` | The child exits with the lease-conflict exit code (section 4a) | No |
| `ConfigError` | The Supervisor's own configuration is invalid, or the child exits with the configuration-error exit code | No |
| `SpawnFailure` | The child cannot be started (missing executable, insufficient permission, …) | No |
| `Exited(code)` | The child exits with any other code | No |

**The set that never triggers a rollback is fixed as**: `PortOccupied`, `LeaseConflict`,
`ConfigError`, `SpawnFailure`, `Exited(_)`, `RedirectRejected`, `UnhealthyTimeout`, `Cancelled`.
The first five, named explicitly by spec §17.22 and #222 v2, are asserted one by one in table-driven
tests to keep the rollback counter at 0.

On `UnhealthyTimeout`: a timeout means the new process gave **no** identity — it may be slow to
start, migrating storage or hung — so the evidence does not prove "the new version is broken". It
therefore triggers no rollback; the child tree is terminated and the run `Stop`s, leaving the
decision to a human. This is consistent with §16 "stop when safety cannot be proven" and is a
**tightening** of #222 v2, not a deviation (#222 v2 does not list the timeout as a rollback class).

### 4a. Child exit-code contract (implemented in octog by P22-B)

Today octog returns 1 for every startup error, so the Supervisor cannot tell a lease conflict
from any other failure. This RFC fixes:

| Exit code | Meaning |
|---|---|
| 0 | Normal exit |
| 1 | Any other (unclassified) error |
| 2 | `ConfigError`: configuration loading or validation failed |
| 3 | `LeaseConflict`: the data-directory lease is held by another Runtime instance |
| 4 | `PortOccupied`: binding the listen address failed (address already in use) |

The Supervisor classifies a child's exit on the exit code alone and never parses stderr (the
pre-spawn port pre-check is a second, exit-code-independent trigger of `PortOccupied`). The lease
**acquisition mechanism** is out of this RFC's scope; it is delivered by P22-B together with
octog's startup pre-check.

### 4b. `supervisor` configuration

The configuration is one strict YAML document (the same format and policy as the operator settings
file): an unknown key, a missing required key or a type mismatch → the Supervisor fails at startup
with `ConfigError` and never spawns the child.

> **Implementation-time amendment (2026-12-24, YAML unification)**: this section originally used a
> hand-written `key = value` text parser. After octog unified configuration on YAML, the Supervisor's
> `--config` also became strict YAML: keys under the `supervisor:` mapping are scalars, while keys
> under its `probe:` sub-mapping are read as `probe.<key>`. The §11 R1 allow-list correspondingly
> gains `yaml_serde` (the same exact version as the root package, `=0.10.7`), and the fixtures
> `v72_supervisor_yaml_serde_allowed` / `v73_supervisor_unlisted_dep_denied` pin that the allow-list
> gained only this crate. Parsing is pure text work and lives in `src/domain/config.rs` (`contracts/`
> names no external crate). Diagnostic semantics are unchanged: only a key or section name appears,
> never a configuration value; the YAML parser's own message is never surfaced because it can echo
> document content. The Non-goals statement "no new dependencies" is therefore amended to "no new
> dependencies beyond `yaml_serde`". No TOML compatibility layer is provided.

| Key | Required | Default | Meaning |
|---|---|---|---|
| `managed_root` | yes | — | The managed root; E5 requires the checkout to lie under it. Must not be a filesystem root or the current user's home directory, and must contain `checkout`; otherwise `ConfigError` |
| `checkout` | yes | — | Path of the managed checkout (octog's Git worktree); reset and rebuild run only here |
| `child_command` | yes | — | Command line (program + arguments) that starts the octog service |
| `child_env` | no | see below | Allow-list of environment variable **names** passed to the child (names only, never values); the default is exactly the set octog reads, so the child can configure itself after `env_clear()` |
| `bind` | yes | — | Base of the health-probe URL, e.g. `127.0.0.1:8080`; must equal the `service.bind` the child is configured with |
| `rebuild_command` | no | `cargo build --locked --release -p octog` | Rebuild command run inside the managed checkout after a rollback |
| `rebuild_timeout_millis` | no | `1800000` | Rebuild timeout |
| `probe.deadline_millis` / `interval_millis` / `request_timeout_millis` | no | `60000` / `500` / `2000` | Probe budget of §2 |

```yaml
supervisor:
  managed_root: 'D:\octog'
  checkout: 'D:\octog\src'
  child_command: 'D:\octog\target\release\octog.exe'
  bind: '127.0.0.1:8080'
  rebuild_timeout_millis: 1800000
  probe:
    deadline_millis: 60000
```

Use single quotes for Windows paths: double-quoted strings interpret backslash escapes.

The default `child_env` allow-list is exactly the set of variables octog's
`Config::from_env()` (`src/bootstrap/config.rs`) reads, listed one by one:

| Source | Variable names |
|---|---|
| `ENV_DATA_DIR` | `OCTOG_DATA_DIR` |
| `ENV_ENGINE_*` | `OCTOG_ENGINE_CHAT`, `OCTOG_ENGINE_TASK`, `OCTOG_ENGINE_FALLBACK_CHAT`, `OCTOG_ENGINE_FALLBACK_TASK` |
| `ENV_LLM_*` | `OCTOG_LLM_BASE_URL`, `OCTOG_LLM_MODEL`, `OCTOG_LLM_API_KEY_ENV`, `OCTOG_LLM_PROVIDER` |
| `ENV_LLM_TASK_*` | `OCTOG_LLM_TASK_BASE_URL`, `OCTOG_LLM_TASK_MODEL`, `OCTOG_LLM_TASK_API_KEY_ENV`, `OCTOG_LLM_TASK_PROVIDER` |
| `ENV_SERVICE_*` | `OCTOG_SERVICE_BIND`, `OCTOG_SERVICE_SHUTDOWN_TIMEOUT_MS` |
| `ENV_SIGNAL_SOURCES_FILE` | `OCTOG_SIGNAL_SOURCES_FILE` |
| Supervisor | `OCTOG_BOOT_ID`, `PATH`; plus `HOME` on Unix (octog's `default_data_dir` falls back to `HOME` when `OCTOG_DATA_DIR` is unset); plus `USERPROFILE`, `APPDATA`, `LOCALAPPDATA`, `TEMP`, `TMP` on Windows (AGENTS.md invariant 8) and `SystemRoot` (Winsock needs it; without it the child cannot bind its listen address) |

- **API key variables**: octog does not read a fixed key variable; it reads the *value* of
  `OCTOG_LLM_API_KEY_ENV` / `OCTOG_LLM_TASK_API_KEY_ENV` (a variable **name**, e.g.
  `OPENAI_API_KEY`) and then reads the variable so named. Before spawning the child the Supervisor
  resolves those two names and adds the named variables to the forwarded set **by name**; neither
  the named variable's name nor its value enters diagnostics or logs (§9). A named variable that
  is not in the explicit list → `ConfigError`.
- **Rule**: `child_env` is an explicit list of names only (no values; values are read by the
  Supervisor from its own environment and forwarded, the configuration file **never holds
  values**); relative to the default set it may only **remove** names or add the variables named
  by `OCTOG_LLM_*API_KEY_ENV`. Names starting with `OCTOG_SUPERVISOR_` are Supervisor-internal
  and form a **deny-list**: their presence is a `ConfigError`. There is no "`OCTOG_*` prefix is
  enough" rule.
- **Keeping the list in step with the source**: the Supervisor cannot depend on octog, so
  this list is a copy on the Supervisor side. P22-B adds an octog test that enumerates every
  `ENV_*` constant in `bootstrap/config.rs` and compares it with the names in this table, failing
  when a constant is added without updating the RFC list; P22-C asserts on the Supervisor side that
  the default `child_env` equals that same set (test id
  `C-14 default_child_env_equals_config_env_constants`). The two tests pin the same literal list,
  so a change on either side is visible to the review of the other.

## 5. Stable anchor

Path: `<data_dir>/supervisor/stable.json`, canonical JSON:

```json
{"commit":"<40-hex>","first_parent":"<40-hex>","recorded_at_millis":<integer>}
```

- **Meaning of the two fields**: `commit` is the proven-healthy stable commit S; `first_parent` is
  the commit that has S as its first parent, i.e. the managed checkout's `HEAD` when the anchor is
  written. The field name follows the spec and #222 v2; it is checked as
  `HEAD == anchor.first_parent`, while `anchor.commit` must equal `HEAD^`.
- **Health check**: the `anchor` probe of the running service only requires HTTP 200 + valid JSON +
  `commit` is 40 hex characters + `boot_id` is 32 hex characters (there is no expected boot id to
  compare with, see §2).
- **Write procedure** (run by the operator before switching to the candidate): the managed
  checkout's `HEAD` has already advanced to the candidate commit C (`C^ == S`) while the running
  service is still the healthy S. `octog-supervisor anchor` does, in order:
  1. one probe of the running service using the weak section-2 health definition (HTTP 200 + valid
     JSON + a 40-hex `commit` + a 32-hex `boot_id`, without comparing `boot_id`); the observed
     `commit` is recorded as S;
  2. read the managed checkout's `HEAD`, recorded as C; require `C != S` (otherwise there is no
     candidate to roll back to and the write is refused);
  3. confirm with `git rev-parse HEAD^` that `C^ == S`; a mismatch refuses the write;
  4. write `{commit: S, first_parent: C, recorded_at_millis}` to a temporary file, `sync_all`, then
     atomically rename it into place.
  Any failure → no file is written, non-zero exit, diagnostics carry only reason codes and commit
  ids.
- The Supervisor's `run` never writes an anchor and never "repairs" a malformed one.
- E2 (`HEAD == first_parent`) and E3 (`commit == HEAD^`) thus corroborate each other on the same
  record: a rollback to S is only allowed while the managed checkout still sits on the candidate C
  recorded back then, and C's parent is exactly the proven-healthy S.

## 6. Rollback eligibility

Preconditions for evaluation: the class is `UnhealthyBootMismatch` and this run has not rolled back
yet. A rollback requires **all** of the following; any miss → `Stop` with a reason code and no reset,
clean or checkout whatsoever:

| # | Condition | How it is checked | Failure reason code |
|---|---|---|---|
| E0 | The observed `commit` is not `unknown` (it is 40 hex characters). The expected commit is always a 40-hex value read with `git rev-parse HEAD` or taken from `anchor.commit` and can never be `unknown`; `unknown` can only come from what the child reports | The in-memory `observed` | `CommitUnknown` |
| E1 | The anchor file exists and parses; `commit` and `first_parent` are 40 hex characters; `recorded_at_millis` is an integer | Read and parse the JSON | `AnchorMissing` / `AnchorMalformed` |
| E2 | The managed checkout's `HEAD` equals `anchor.first_parent` (the candidate C recorded back then) | `git rev-parse HEAD` | `HeadNotAnchorParent` (includes `HEAD == anchor.commit`: already on the stable commit, nothing to roll back to) |
| E3 | `anchor.commit` is the first parent of `HEAD` | `git rev-parse HEAD^` | `FirstParentMismatch` |
| E4 | The worktree is clean and holds no ignored file a reset would overwrite | In the output of `git status --porcelain --ignored --untracked-files=all`, every `!!` line must have the path `target/` or lie under it; any other `!!` line (an ignored file) → `Stop`, no reset. `reset --hard` overwrites an ignored file whose path the target commit tracks, so ignored files are protected too | `WorktreeDirty` / `IgnoredFilesPresent` |
| E5 | The checkout's canonical path lies under the configured `managed_root` (component-by-component, after resolving symbolic links), **and** the canonicalized `git rev-parse --show-toplevel` equals the configured `checkout` — the repository root Git actually discovers is the checkout itself, not some parent repository outside `managed_root`; that `managed_root` itself is neither a filesystem root nor a home directory is validated at startup (§4b). A failed startup validation → `ConfigError`; a failed re-check before the reset → `Stop` | `std::fs::canonicalize` on both sides + `git rev-parse --show-toplevel` | `OutsideManagedRoot` / `RepositoryRootOutsideManagedRoot` |
| E6 | This run's rollback counter is 0 | In-memory counter | `RollbackBudgetExhausted` |

E2 and E3 together guarantee a rollback spans exactly one commit: what currently runs is a direct
child of the stable commit, and the rollback target is that commit's parent. An unreachable
`anchor.commit`, a checkout that is not a repository or a failing Git command → `Stop`
(`GitFailure`), again without a reset.

## 7. Rollback execution

Once eligibility holds, the following runs in a fixed order; any failure → `Stop`:

1. Terminate the whole child process tree (Windows `taskkill /T /F`; Unix process group). When the
   whole tree cannot be confirmed gone within the bound → `Stop` (`RollbackFailed` /
   `ChildNotStopped`, exit code 21) without reset, rebuild or restart; a reaped direct child is
   not a terminated tree (a `TERM`-ignoring descendant survives on Unix), so the group still
   receives `KILL`.
2. **Only inside the managed checkout**, run `git reset --hard <anchor.commit>` (working directory =
   the managed checkout; E5 is re-validated first, including the repository root). After the child
   has stopped and **immediately** before the reset, re-run E4 on
   `git status --porcelain --ignored --untracked-files=all` (ignored-file rule included); an output
   that fails E4 → `Stop` (`WorktreeDirty` / `IgnoredFilesPresent`) without a reset — the child may
   have written files between E4 and this re-check. The re-check narrows the window but cannot
   close it: **concurrent edits to the managed checkout are unsupported while the Supervisor
   runs**, and operators must not modify it during `run`. **Never** run `git clean`, and **never**
   run a Git write operation on any repository other than the managed checkout.
3. Exactly one rebuild: run the build command inside the managed checkout with the environment
   `OCTOG_COMMIT=<anchor.commit>` (`supervisor.rebuild_command`, default
   `cargo build --locked --release -p octog`), under a timeout (`rebuild_timeout_millis`,
   default 1800000). Failure → `Stop`. The rebuild process also runs with `env_clear()` and only
   the same platform allow-list as the child (Windows `USERPROFILE` / `APPDATA` / `LOCALAPPDATA` /
   `TEMP` / `TMP` / `SystemRoot`; Unix `HOME`) plus `PATH`, `CARGO_HOME`, `RUSTUP_HOME` and
   `OCTOG_COMMIT`; it **never** forwards LLM key variables or any `OCTOG_LLM_*`.
4. Exactly one restart: spawn with a fresh `OCTOG_BOOT_ID`, `expected commit = anchor.commit`, and
   run the section-2 probe again.
5. `Healthy` after the restart → exit 0 (diagnostics record `RolledBack`); otherwise → `Stop`,
   non-zero exit, **no further decision**.

**What the reset removes**: `git reset --hard` only restores uncommitted modifications of
**tracked** files inside the managed checkout; E4 has already guaranteed a clean worktree (including
no untracked files), so in the normal case the reset removes nothing. Uncommitted work inside the
managed checkout is the one thing a reset would remove — which is exactly why E4 is a precondition.
The Supervisor neither reads nor writes user work outside the managed checkout (other repositories,
other worktrees, the data directory).

## 8. Budget and stop conditions

| Counter | Limit | When exceeded |
|---|---|---|
| Rollbacks (reset) | 1 per run | Never happens: there is no second decision |
| Rebuilds | 1 per run | Same |
| Restarts | 1 per run | Same |
| Probe requests | `ceil(deadline / interval)` | `UnhealthyTimeout` |

`Stop` is terminal: sanitized diagnostics are emitted, the child tree is terminated, the process
exits non-zero. There is no "one more try" and no background loop. Trying again is a human running
the Supervisor again.

## 9. Diagnostics

Diagnostics are one JSON line (stdout) and a `tracing` event with the same content:

```json
{"verdict":"UnhealthyBootMismatch","rollback":"Stop","reason":"WorktreeDirty",
 "probe":{"requests":7,"duration_millis":30400},
 "expected":{"commit":"<40-hex>","boot_id":"<32-hex>"},
 "observed":{"commit":"<40-hex|unknown>","boot_id":"<32-hex|none>","http_status":200},
 "child":{"exit_code":null,"ran_millis":31000},"counters":{"rollback":0,"rebuild":0,"restart":0}}
```

Allowed: classes, reason codes, counts, durations, commit ids, boot identity, HTTP status codes,
exit codes. **Forbidden**: environment values, tokens, prompts, model output, absolute user paths
(the managed root and data directory are referred to by key names such as `managed_root` /
`data_dir`, never by value), raw Git stderr, raw HTTP bodies. Sanitization is the pure function
`sanitize(Diagnostics) -> Diagnostics` in `decision.rs`, covered by table-driven tests.
`ConfigError` diagnostics carry **key names** and reason codes only, never configuration values.

## 10. Separation from TaskWatchdog

| | Process Supervisor (this RFC) | TaskWatchdog (`runtime/watchdog.rs`) |
|---|---|---|
| Supervises | the octog service process | persisted Task rows |
| Triggered by | child exit / probe timeout / cancellation | fixed scan interval + Task timeout |
| Action | classify, at most one rollback, `Stop` | move a Task from a running state to `Failed` |
| Writes the database | **never** | yes (`task_events`, `outbox`, one transaction) |
| Replays side effects | **never** | never (`Unknown` is not replayed) |
| Process management | starts/terminates one child tree | none |
| Replaces the deployment platform | **no** | no |

The Supervisor does not depend on octog, so it cannot touch Task/Operation facts even at the
type level. TaskWatchdog keeps handling only Task timeout transitions; the two share no state.

## 11. archcheck isolation rules (implemented in P22-B)

| Rule | What is checked | Fixture (allow / deny) |
|---|---|---|
| R1 Dependency allow-list | The `[dependencies]` of `crates/octog-supervisor` may only contain `tokio`, `tokio-util`, `serde`, `serde_json`, `yaml_serde`, `thiserror`, `anyhow`, `tracing`, `reqwest`, `getrandom` (`std` is not counted) | `v57_phase22_allowlist` (exit 0), `v72_supervisor_yaml_serde_allowed` (exit 0) |
| R2 No business dependency | `crates/octog-supervisor` must not depend on `octog`, `sqlx`, `rmcp`, `agent-client-protocol`, `axum`, or any engine/model SDK | `v58_supervisor_depends_on_core_denied` (exit 1) |
| R3 No reverse dependency | No product crate under `crates/` other than `crates/octog-supervisor` itself may depend on `octog-supervisor` | `v59_core_depends_on_supervisor_denied` (exit 1) |
| R4 Storage and SDKs | `crates/octog-supervisor` must not depend on storage drivers or protocol SDKs (the storage/SDK subset of R2) | `v60_supervisor_storage_dep_denied` (exit 1) |
| R5 Phase | Root `Cargo.toml` has `phase = 22`; `PHASE_SCOPES` gains a Phase 22 row whose **cumulative set is identical to Phase 21** | `v55_phase21_allowlist` keeps pinning that the Phase 21 row is not removed |

- Allowed `[dev-dependencies]` for R1: `serde_json`, `tempfile`, `tokio` (the `net` feature is
  needed to run the fake child HTTP server). `axum`, `tower` and `http-body-util` are not needed:
  integration tests write a minimal HTTP/1.1 response by hand over `tokio::net::TcpListener`.
- R2–R4 match by crate name in `tools/archcheck/src/lib.rs` (a new product crate does not
  automatically gain an exemption).
- Known boundary: "crate name" is `package.name` and the dependency key as written (a `package =`
  rename is judged by the package it names). The gate does not resolve `[workspace.dependencies]`
  aliases or `path` crates, so a manifest that renames the Supervisor crate itself in the workspace
  falls outside R1–R4; the fixture `v59` pins the plain `octog-supervisor` spelling only.
- `FIXTURES.md` gains the four case rows and four negative-control rows; `EXPECTED_CASES` is updated
  to the actual case count.
- Core's `FORBIDDEN_CORE_PATHS` already covers `crates/octog-supervisor` and the `v57_`–`v6` fixture
  prefixes, so it needs no change.

**Layout inside the crate**: `tools/archcheck/src/lib.rs` requires every `src/<dir>/*.rs` of a
product crate to be a registered layer, and the binary must be `src/main.rs`. Hence:

```text
crates/octog-supervisor/
  src/main.rs              # binary octog-supervisor: argument parsing, assembly, exit codes
  src/lib.rs               # pub mod contracts; pub mod domain; pub mod adapters;
  src/domain/decision.rs   # pure decision core: probe budget, classification, E0–E6, counters, sanitization
  src/domain/config.rs     # configuration document parsing (strict YAML, §4b implementation-time amendment)
  src/adapters/process.rs  # spawn / env_clear / process-tree reaping
  src/adapters/probe.rs    # reqwest client with redirect::Policy::none()
  src/adapters/git.rs      # rev-parse / status / reset --hard, managed checkout as the only working directory
  src/contracts/mod.rs     # Port traits (ProcessRunner / Prober / GitCheckout) and configuration types
```

`domain` is a layer archcheck already registers, and `decision.rs` does no I/O; there is no
`src/bin/` and no new global layer.

## 12. Traceability (spec §17.22)

Test id prefixes: `C-` = `decision.rs` unit test (P22-C), `D-` = integration test with a fake child
(P22-D), `E-` = `#[ignore]` end-to-end (P22-D).

| §17.22 bullet | RFC section | Test id | Negative fixture |
|---|---|---|---|
| An old process answering 200 with a mismatched boot identity must not be judged healthy | §1, §2, §4, §6 | `C-01 classify_rejects_200_with_foreign_boot_id`, `C-02 classify_rejects_200_with_commit_mismatch` (three cases: expected commit `unknown`, observed commit `unknown`, short SHA → `unknown`; also asserts E0 `CommitUnknown` never rolls back), `D-01 old_process_answering_after_spawn_is_boot_mismatch_not_healthy` | — |
| Port occupied, lease conflict and configuration error must not trigger a rollback | §4, §4a, §4b, §8 | `C-03 port_occupied_lease_conflict_config_error_never_rollback` (including exit code 4; also asserts `SpawnFailure`, `Exited(_)`, `RedirectRejected`, `UnhealthyTimeout`, `Cancelled`), `C-13 config_rejects_unknown_key_and_unsafe_managed_root` (including the `OCTOG_SUPERVISOR_*` deny-list and a named key variable absent from the list), `C-14 default_child_env_equals_config_env_constants` (the octog counterpart is added by P22-B), `D-02 occupied_port_stops_without_reset` (pre-spawn pre-check finds a foreign `boot_id`), `D-03 child_exit_code_4_is_port_occupied_without_reset`, `D-09 rebuild_env_forwards_toolchain_but_never_llm_keys` | — |
| Refuse the rollback when the stable marker is missing/malformed, the worktree is dirty, the current commit already equals stable, or the first parent does not match | §5, §6 | `C-04 rollback_refused_on_missing_or_malformed_anchor`, `C-05 rollback_refused_on_dirty_worktree`, `C-15 rollback_refused_on_ignored_files_other_than_target`, `C-06 rollback_refused_when_head_equals_stable`, `C-07 rollback_refused_on_first_parent_mismatch`, `C-08 rollback_refused_outside_managed_root`, `C-16 rollback_refused_when_repository_root_is_not_the_checkout` (each also asserts: no reset call, counters at 0), `D-10 ignored_files_other_than_target_stop_without_reset`, `D-11 repository_root_outside_managed_root_is_refused_without_reset` | — |
| When every condition holds, roll back at most once; still unhealthy after the rollback must stop, never loop | §7, §8 | `C-09 second_rollback_is_never_decided`, `C-10 second_rebuild_or_restart_is_never_decided`, `D-04 eligible_run_resets_rebuilds_restarts_once_then_stops` (including the cleanliness re-check before the reset), `D-05 healthy_after_rollback_exits_zero`, `D-07 anchor_requires_valid_identity_but_no_expected_boot_id`, `E-01 real_checkout_end_to_end` | — |
| Supervisor cancellation, child exit, timeouts and diagnostic output are bounded and leak no sensitive environment | §2, §8, §9 | `C-11 diagnostics_carry_no_env_values_tokens_or_absolute_paths` (including `ConfigError` with key names only), `C-12 probe_request_budget_is_bounded`, `D-06 cancel_kills_child_tree_within_bound`, `D-08 child_exit_before_deadline_is_classified_within_bound` | — |
| archcheck negative controls prove the Supervisor cannot depend on the business layer nor be modified by Core | §11 | `cargo test -p octog-archcheck` (byte-for-byte fixture comparison); on the Core side the Phase 21 `core_rejects_supervisor_paths_even_if_configured` keeps applying | `v57_phase22_allowlist`, `v58_supervisor_depends_on_core_denied`, `v59_core_depends_on_supervisor_denied`, `v60_supervisor_storage_dep_denied` |

Rule-by-rule mapping to fixtures:

| Rule | Allow fixture | Deny fixture |
|---|---|---|
| R1 Dependency allow-list | `v57_phase22_allowlist`, `v72_supervisor_yaml_serde_allowed` | `v60_supervisor_storage_dep_denied` (`sqlx`, outside the allow-list), `v73_supervisor_unlisted_dep_denied` (`toml`, outside the allow-list) |
| R2 No business dependency on `octog` | `v57_phase22_allowlist` | `v58_supervisor_depends_on_core_denied` |
| R3 No reverse dependency | `v57_phase22_allowlist` | `v59_core_depends_on_supervisor_denied` |
| R4 No storage/SDK | `v57_phase22_allowlist` | `v60_supervisor_storage_dep_denied` |
| R5 Phase 22 row = Phase 21 cumulative set | `v57_phase22_allowlist` | `v55_phase21_allowlist` / `v56_phase21_denied` unchanged |

# Drawbacks

- `UnhealthyBootMismatch` is the only rollback class, which means "the new version does not come up
  at all" (`Exited`, timeout) is not rolled back automatically. This is deliberate: without an
  identity there is no proof of who is behind the port, and an automatic rollback might revert a
  commit unrelated to the failure.
- `git reset --hard` inherently discards uncommitted work inside the managed checkout; E4 turns that
  into a precondition instead of a remedy after the fact, at the price that a dirty worktree always
  requires a human.
- The anchor must be written explicitly by a human; a deployment that forgets it never rolls back
  automatically and simply stops at `AnchorMissing`.
- `run` assumes the spawned binary comes from the managed checkout's `HEAD`; a checkout advanced
  without a rebuild ends as one rollback — the conservative, intended outcome (§2).
- Exit codes 2/3/4 are a new outward contract of octog; callers relying on "non-zero means
  failure" are unaffected, but anyone who assigned another meaning to 2/3/4 must migrate.

# Rationale and alternatives

- **Boot identity on `/healthz` vs a separate port/Unix socket**: reusing `/healthz` adds no
  listening surface and the Supervisor needs only one HTTP client; a separate socket needs either
  unsafe named pipes on Windows or extra configuration.
- **Supervisor-generated `OCTOG_BOOT_ID` passed to the child vs a self-reported id**: with a
  self-reported id the Supervisor cannot tell "the new process's id" from "the old process's id";
  once the Supervisor assigns it, the expected value is known before spawn.
- **Exit codes vs parsing stderr**: stderr carries logs and absolute paths; parsing it is both
  fragile and in conflict with the sanitization requirement of §9.
- **Roll back to the anchor `commit` vs to `HEAD^`**: the anchor records a commit a human proved
  healthy; `HEAD^` is only topology. E2/E3 check both: the anchor supplies the semantics, `HEAD^`
  supplies verifiability.
- **Supervisor as a daemon vs one bounded run**: a daemon competes with the deployment platform's
  process manager and inherently invites restart loops; one bounded run removes the loop
  structurally.
- **Letting a timeout trigger a rollback**: rejected, see the first Drawback.

# Prior art

- Spec §2.1 (component separation), §14 (immutable supervision boundary), §16 Phase 22, §17.22.
- RFC 0268 §4 Core path policy: `FORBIDDEN_CORE_PATHS` already lists Supervisor paths as permanently
  forbidden.
- AGENTS.md invariant 8 (`env_clear()` + allow-listed environment, whole-process-tree reaping) and
  invariant 10 (`CancellationToken`).

# Security considerations

- **Environment isolation**: the child runs with `env_clear()` and only receives the default
  `child_env` names of §4b (the variables octog reads, the platform-required ones,
  `OCTOG_BOOT_ID`); the rebuild process only adds the toolchain variables and `OCTOG_COMMIT`
  (§7). The Supervisor's own configuration (managed root, data directory) is not passed to the
  child, and `OCTOG_SUPERVISOR_*` is never forwarded.
- **Redirects**: `redirect::Policy::none()`; any 3xx is a rejection, so the probe cannot be lured to
  an arbitrary address.
- **Path boundary**: E5 canonicalizes both the managed root and the checkout and compares them
  component by component; a symbolic link escaping the managed root → `OutsideManagedRoot`. Git
  write operations use only the managed checkout as working directory.
- **Immutable supervision**: Core cannot modify `crates/octog-supervisor` or the `v57_`–`v60`
  fixtures; the Supervisor does not depend on octog, so no Runtime configuration can rewrite
  its policy.
- **Logs and diagnostics**: the forbidden list of §9; Git stderr, HTTP bodies and environment values
  never enter diagnostics.
- **Anchor writing**: only after the service is proven healthy, by an explicit operator action;
  written through a temporary file and an atomic rename.

# Migration

None. `crates/octog-supervisor` is a new component; `/healthz` changing from the plain text `ok` to
JSON is a breaking change for existing probes and is documented by P22-B in `docs/DEPLOYMENT.md` and
`README*.md`. The same applies to exit codes 2/3.

# Deviations from #222 v2

None expected. Verification result:

- All ten fixed design boundaries of #222 v2 appear in §1–§11 with the same semantics.
- Two **clarifications** (not deviations): `UnhealthyTimeout` does not trigger a rollback (#222 v2
  does not list the timeout as a rollback class; this RFC makes it an explicit "no"); the exit-code
  2/3 contract (#222 v2 requires telling a lease conflict from a configuration error but fixes no
  mechanism).
- No boundary was found that cannot work.

# Unresolved questions

- (Closed) `reqwest::redirect::Policy` is available in `reqwest 0.12` with
  `default-features = false`: `pub mod redirect` has no feature gate (checked against
  `reqwest-0.12.28/src/lib.rs`, 2026-12-20).
- Writing the anchor implies rebuilding the candidate C in the same managed checkout while S is
  still running; on Windows the running `octog.exe` is locked, so the rebuild must target a
  different output directory or S must be stopped first. #280 fixes one of the two in
  `docs/DEPLOYMENT.md`.
- The data-directory lease acquisition mechanism (file lock, SQLite lock or an OS primitive) is
  decided by P22-B; this RFC fixes only exit code 3.
- Executable resolution of the default rebuild command on Windows (`cargo.exe` vs `cargo.cmd`) is
  handled by P22-D.
- Whether the pre-rollback binary is kept (to roll forward by hand) is left to
  `docs/DEPLOYMENT.md`.

# Future possibilities

- Multiple historical anchors (rolling back to an earlier stable commit) need new eligibility rules
  and an anchor format change; not in Phase 22.
- Exposing the probe result to the deployment platform's health-check endpoint.

# Amendments

- 2026-12-20: initial version (P22-A, #277).
- 2026-12-20: review revision (PR #281): exit code 4, `BootMismatch` restricted to after spawn,
  the `[supervisor]` configuration table, E0 for `unknown` commits, the `anchor` health
  definition, the `src/domain` / `src/adapters` layout, the cleanliness re-check before the reset,
  `ConfigError` diagnostics and several clarifications.
- 2026-12-20: second review revision (PR #281): the default `child_env` is now the exact set of
  octog `ENV_*` constants, key variables named by `OCTOG_LLM_*API_KEY_ENV` are forwarded by
  name, the `OCTOG_SUPERVISOR_*` deny-list, and two tests keeping the list in step with the
  source; `anchor` step 1 uses the weak health definition; the rebuild process environment; E0
  applies to the observed commit only.
- 2026-12-20: third review revision (PR #281, CodeRabbit and the independent reviewer): E4 covers
  ignored files (anything but `target/` → `IgnoredFilesPresent`), E5 validates that
  `git rev-parse --show-toplevel` equals the checkout, E4 is re-checked before the reset and
  concurrent edits are declared unsupported during a run, the §4 row states the `CommitUnknown`
  stop for an `unknown` commit explicitly, and `HOME` joins the Unix platform allow-list.
- 2026-12-20: P22-D revision (#280): `SystemRoot` joins the default Windows `child_env`.
  Verified during implementation: after `env_clear()` Winsock cannot initialise without
  `SystemRoot`, the child fails to bind its listen address and exits with 4, so a real child never
  reaches the probe. The rebuild process allow-list on Windows already contained `SystemRoot`.
- 2026-12-20: P22-D review revision (#284): §7 step 1 names its reason code `ChildNotStopped`: a
  child tree that cannot be terminated within the bound stops the run (exit code 21) and nothing
  is reset. Also fixed while implementing: cancellation is re-checked after the child is stopped
  and before the reset, the rebuild wait is cancellable and kills the build tree, and
  `UnhealthyAfterRollback` always exits with 23.
- 2026-12-26 (#75): crate and path names updated to the root package `octog` (RFC 0291), and
  the "code facts" list in the Motivation is now labelled as the state at `main@2b4be09` with
  the two items P22-B superseded marked in place.

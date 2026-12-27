# octog deployment and rollback

English | [简体中文](DEPLOYMENT.zh-CN.md)

This document describes local deployment preparation from Phase 7 and the wiring status of the main
service routes in Phases 18–20. It is not a cloud-provider production runbook; any target not
verified on this machine is recorded as `NOT_RUN` and must not be claimed production-ready.

## Release artifacts

1. Pin the commit and platform:

   ```powershell
   git rev-parse HEAD
   rustc --version
   ```

2. Build the release binaries from the repository root:

   ```powershell
   cargo build --locked --release
   ```

3. Record the outputs:
   - `target/release/octog.exe` (Windows)
   - `target/release/octog-archcheck.exe` (Windows)
   - `target/release/octog-supervisor.exe` (Windows, Phase 22; see "Process Supervisor" below)
   - Linux/macOS counterparts have no `.exe` suffix.
4. Artifacts must agree with all three of the following:
   - `version` in `Cargo.toml`;
   - the commit hash printed by `git rev-parse HEAD`;
   - the configuration entry points declared in `config/octog.example.env`.

## Startup

```powershell
$env:OCTOG_DATA_DIR = "D:\octog\data"
$env:OCTOG_SERVICE_BIND = "127.0.0.1:8080"
$env:OCTOG_SERVICE_SHUTDOWN_TIMEOUT_MS = "10000"
.\target\release\octog.exe
```

The default binds only `127.0.0.1`. Do not expose the service to the public internet; the repository
does not yet ship TLS, authentication, or reverse-proxy configuration.
`GET /metrics` is delivered under the same boundary: deployments should restrict it to a
trusted monitoring network by default, or enforce access control through a reverse proxy; never
expose an unprotected metrics endpoint directly to the public internet. Even when the metrics
snapshot is DLP-sanitized, metric names, labels, and runtime status can still leak system
information.

## Main service routes (wired in Phases 18–20)

The main service has only one assembly entry point, `bootstrap::build_persistent`; the status in the
table below reflects routes actually merged by that entry point, not library-level tests. The four
statuses mean: **contract** defined by the specification; **library** implemented with library-level
tests; **wired** reachable from the main Router built by `build_persistent`; **real integration**
verified against real external systems.

| Capability | Route | contract | library | wired | real integration |
| --- | --- | --- | --- | --- | --- |
| Liveness / readiness | `GET /healthz`, `GET /readyz` | Yes | Yes | Yes | Local process `NOT_RUN` |
| Task API and Schema | `/api/tasks`, `/api/schema/tasks` | Yes | Yes | Yes | Local process `NOT_RUN` |
| Runtime status snapshot | `GET /api/status` | Yes | Yes | Yes | Local process `NOT_RUN` |
| Prometheus metrics | `GET /metrics` (same snapshot as `/api/status`; no authenticator) | Yes (Phase 7 library export) | Yes | Yes | Local process `NOT_RUN` |
| Task Watchdog SSE | `GET /api/watchdog/events` | Yes | Yes | Yes | Local process `NOT_RUN` |
| Phase 20 Inbox | `GET /api/inbox`, `POST /api/inbox/{intent_id}/close`, `POST /api/inbox/{intent_id}/ignore` | Yes | Yes | Yes | Local process / real notification channel `NOT_RUN` |
| Operation review | `POST /api/operations/{operation_id}/review` | Yes | Yes | Yes (default 401) | External authentication `NOT_RUN` |
| trusted-host status / outcome | `/api/trusted-host/retention-orchestration/...` | Yes | Yes | Yes (fail-closed) | `NOT_RUN` |
| trusted-host audit | `GET /api/trusted-host/retention-orchestration/audit` | Yes | Yes | Yes (fail-closed) | `NOT_RUN` |
| trusted-host Schema | `GET /api/schema/trusted-host/retention-orchestration` | Yes | Yes | Yes | Local process `NOT_RUN` |
| Real authentication / authorization provider | — | No | No | No | `NOT_RUN` |
| TLS termination, reverse proxy, public exposure | — | No | No | No | `NOT_RUN` |
| Docker Sandbox | — | Yes (RFC 0268) | Yes | No (wired only: when `evolution` is configured, the Composition assembles `ToolValidator`, accessed via `Composition::evolution_tool()`; no HTTP entry point, no caller) | Real Docker integration `NOT_RUN` |
| Controlled evolution Skill / Core | — | Yes (RFC 0268) | Yes | No (wired only: when `evolution` is configured, the Composition assembles `SkillPipeline` and `CorePipeline`, accessed via `Composition::evolution_skill()` / `evolution_core()`, counters via `Composition::evolution_metrics()`; no HTTP entry point, no caller. Core's source checkout comes from the workspace that built this binary: when `evolution` is enabled, the runtime environment must be able to access a main checkout where the build-time workspace has a `.git` directory and Git itself recognizes it as the repository root (`git rev-parse` toplevel matches `.git`); linked worktrees and empty `.git` directories are rejected, and merely moving the binary does not cause startup failure; failed preflight returns a configuration error containing no absolute paths; preflight runs before opening the ledger and startup reconciliation, so configuration errors do not clean up any approvals; configurable source-checkout keys require an RFC 0268 revision. Core's cargo gate runs with the service account's own permissions, not a restricted identity; ``evolution.core` allowed_paths` constrains only committed content; on Windows, grandchild processes left behind after the gate exits normally cannot be detected (open question in RFC 0268). Requests ending in `NeedsHumanCheck` and Worktrees with ignored files outside `target/` are never removed by retention cleanup and must be inspected by operations and removed manually with `git worktree remove`) | Real cargo gate `NOT_RUN` (tests use a fake `GateRunner`; `core_real_cargo_gates_pass_on_the_repository` is `#[ignore]` by default); real Docker likewise `NOT_RUN` |

Boundaries that must be stated accurately:

- **Operation review** requires a trusted host policy injected through `build_persistent_with_review_host`.
  Verify default denial before rollout. The binary provides no login, session or CSRF protection.
  Withdraw the policy to stop new HTTP reviews. Preserve committed audit records.
- **Automatic review** is disabled by default. A trusted host must register a read-only reader
  with `ToolGovernance::with_verifier` and bind an exact tool name using `with_verifier_binding`.
  A local idempotency key alone never permits a lookup. Use `ServiceLifecycle::serve` to run
  the startup pass. It checks at most 32 operations with up to 4 concurrent lookups, 2 seconds
  per lookup and 10 seconds total. Remove bindings to disable future passes. Removing the HTTP
  policy alone has no effect on these bindings. Only scripted readers have been tested.
- **Retention routes fail closed**: the main service has no authenticator, and authorization is
  fixed at `Unauthorized` when wired. These routes are reachable (not 404), but every protected
  request returns a uniform `401 {"error":"unauthorized"}` and is rejected before parsing bodies,
  query parameters, or accessing repositories. Before hosts can actually use these routes, an
  assembly that maps authentication results to `TrustedHostAuthorizationExtractor::Authorized` must
  be delivered; that is follow-up work, not the current state.
- **SSE**: after each Watchdog transition of a Task to `Failed` through the state machine, the
  `task_timeout` event is broadcast to all connected subscribers, with only the Task id in the
  payload. On graceful shutdown, streams are actively ended by the service and are not held open by
  idle connections. Event streams are best effort for slow consumers: each subscriber has a bounded
  buffer, and lagging subscribers skip missed events (no reordering, no replay); clients needing
  exact state should resynchronize through the Task API.
- **Runtime status snapshot**: contains only Task state counts, queue, Engine identifiers, sanitized
  resource keys, and recent errors; no prompts, model output, credentials, or paths. A failed
  snapshot returns a 503 without a reason. The Background Track queue state is not yet wired into
  production assembly; the capacity in the `queue` block is a configuration constant and its counts
  are always 0, so it is a placeholder; Task state counts, resources, and recent errors come from
  real persisted state.
- **Phase 20 Inbox**: the main Router has wired query, close, and ignore routes; no external
  notification channel is configured by default, and real channel delivery is outside Phase 20
  acceptance scope. The service still has no authentication or TLS and can only run within the
  loopback boundary described here.
- The "local process `NOT_RUN`" entries in the table mean: route reachability, real loopback SSE
  listening, and graceful shutdown are proven by Composition-level tests
  (`phase18_service_router_composition`, Linux loopback), but this document has not been verified by
  manually starting a release binary. On hosts where loopback TCP is unavailable (for example,
  Windows environments blocked by the local network driver), that test fails with a timeout in case
  A-05; this is an environment limitation, not a behavioral difference in the routes.

## Health checks

```powershell
Invoke-RestMethod http://127.0.0.1:8080/healthz
Invoke-RestMethod http://127.0.0.1:8080/readyz
```

`/healthz` proves only that the process can still execute routes and reports process identity: since
Phase 22-B (RFC 0269 §1) it returns `200` JSON
`{"status":"ok","version":"<VERSION>","commit":"<40-hex|unknown>","boot_id":"<32-hex>"}` rather than
plain-text `ok` — old probes that only check for literal `ok` must migrate. `commit` comes from
compile-time `OCTOG_COMMIT` and is `unknown` when absent or not 40 lowercase hexadecimal characters;
`boot_id` is randomly generated on each startup (or uses the value when the Supervisor specifies
`OCTOG_BOOT_ID`) to distinguish "the process from this boot" from "an old process on the same
port". `/readyz` checks storage availability with a bounded task query. Do not forward
traffic when it returns 503.

Startup failure exit codes are part of the Supervisor contract (RFC 0269 §4a); scripts should decide
by exit code rather than stderr:

| Exit code | Meaning | Action |
| --- | --- | --- |
| 0 | Normal exit (including graceful shutdown) | — |
| 1 | Other unclassified error | Inspect the `Error:` line on stderr |
| 2 | Configuration loading or validation failed | Fix the environment variables |
| 3 | Data directory is held by another running octog instance (pid recorded in `<data_dir>/octog.lock` is still alive) | Stop the other instance, or delete the lease file after confirming it is not octog |
| 4 | Listen address is already in use | Release the port |

The lease file `<data_dir>/octog.lock` is written on successful startup (`pid` / `boot_id` /
`acquired_at_millis`) and removed on normal exit (re-read before deletion; only delete the file if
it still records this process's pid). It remains after a forced kill; on the next startup, if the
recorded pid no longer exists, the file is first atomically renamed to take over (only one of two
concurrent startups can succeed), then a new record is published atomically via a temporary file +
hard link, so there is no false conflict. Unparseable new records and failed liveness queries
(`tasklist` cannot run or exits non-zero on Windows) are treated as conflicts; only records that
cannot be parsed, have exceeded the stale window, and cannot prove a live pid are taken over. The
filesystem hosting the data directory must support hard links (FAT/exFAT do not), otherwise startup
refuses to publish with exit code 1. This is best-effort mutual exclusion, not a lock: when a pid
has been reused, startup conservatively refuses.

## Process Supervisor (Phase 22, RFC 0269)

`octog-supervisor` is one **bounded** run, not a daemon: it starts the octog service process, uses a
bounded probe to prove "the process behind the port is the expected commit from this startup", and
performs **at most one** rollback only when the new binary's identity does not match and all safety
conditions are provable, then exits. Long-term process supervision remains the deployment platform's
responsibility (systemd, container orchestration, etc.); once the Supervisor judges the child
healthy, the child keeps running and the Supervisor exits 0.

### Running

```powershell
# Supervisor and child share the data directory; the anchor is at <data_dir>\supervisor\stable.json
$env:OCTOG_DATA_DIR = "D:\octog\data"
# 1. Build the Supervisor first.
cargo build --locked --release -p octog-supervisor
# 2. Build the child inside the managed checkout with OCTOG_COMMIT: the child starts with
#    env_clear(); the Supervisor injects only OCTOG_BOOT_ID and does not forward OCTOG_COMMIT.
#    Without it the child's commit is unknown and it can never pass the expected-commit check.
git -C D:\octog\src rev-parse HEAD                   # candidate C (full 40 hex)
$env:OCTOG_COMMIT = "<C>"
#    Build the candidate to a separate target directory: if the stable version is running from
#    D:\octog\src\target\release\octog.exe, building into the same directory fails because the exe
#    is locked (see the Windows note below). Name the directory after the candidate commit: after
#    the previous successful run, the stable version runs from its own candidate directory, so
#    reusing that directory hits the locked exe again.
$candidate = "D:\octog\target-" + $env:OCTOG_COMMIT.Substring(0, 12)
cargo build --locked --release --manifest-path D:\octog\src\Cargo.toml --target-dir $candidate -p octog
$env:OCTOG_SERVICE_BIND = "127.0.0.1:8080"           # must equal bind in supervisor.conf
# 3. Start one bounded run; child_command points to the binary produced in the previous step.
.\target\release\octog-supervisor.exe run --config .\supervisor.conf
```

`supervisor.conf` is one strict YAML document (RFC 0269 §4b); unknown keys, missing required keys,
duplicate keys, and type mismatches all end with exit code 2 before spawning, and diagnostics contain
only key or section names. YAML `#` comments are supported. No TOML compatibility layer exists.
Use single quotes for Windows paths and command lines: double-quoted YAML strings interpret
backslash escapes.

```yaml
supervisor:
  # Managed root; must not be a filesystem root or the home directory
  managed_root: 'D:\octog'
  # Managed Git checkout; must be exactly the repository root
  checkout: 'D:\octog\src'
  # Program + arguments, split on whitespace (paths must not contain spaces); points to a binary built with OCTOG_COMMIT
  child_command: 'D:\octog\target-<first 12 chars of C>\release\octog.exe'
  # Must equal the OCTOG_SERVICE_BIND forwarded to the child (if forwarded); mismatch exits 2
  bind: '127.0.0.1:8080'
  # Default; runs once inside the managed checkout with OCTOG_COMMIT=<anchor.commit>
  rebuild_command: 'cargo build --locked --release --target-dir D:\octog\target-<first 12 chars of C> -p octog'
  rebuild_timeout_millis: 1800000
  # Default = RFC §4b full table (including OCTOG_DATA_DIR, OCTOG_SERVICE_BIND, OCTOG_BOOT_ID, PATH, etc.).
  # List these only when they are set in the Supervisor environment: selectors and the key variables
  # they name must be forwarded together; model provider settings (OCTOG_LLM_BASE_URL / OCTOG_LLM_MODEL)
  # likewise reach the child only when listed — omit them and the child registers no model engine.
  child_env: 'OCTOG_DATA_DIR OCTOG_SERVICE_BIND OCTOG_BOOT_ID PATH OCTOG_LLM_API_KEY_ENV OPENAI_API_KEY OCTOG_LLM_BASE_URL OCTOG_LLM_MODEL'
  probe:
    deadline_millis: 60000
    interval_millis: 500
    request_timeout_millis: 2000
```

- The child starts with `env_clear()` and receives only the variables listed in `child_env` (values
  taken from the Supervisor's own environment) plus `OCTOG_BOOT_ID`; variables named by
  `OCTOG_LLM_API_KEY_ENV` / `OCTOG_LLM_TASK_API_KEY_ENV` must be explicitly listed in `child_env`.
  `OCTOG_SUPERVISOR_*` is never forwarded. The Windows default table additionally contains
  `SystemRoot` (required by Winsock; see the RFC revision).
- Keep `SystemRoot` available to the Supervisor on Windows. Its `taskkill /T /F` helper
  receives only `PATH` and `SystemRoot` from the Supervisor, independently of `child_env`.
  Without `SystemRoot`, the helper can fail to load a system module and leave the child running.
  If termination cannot be confirmed, rollback stops before reset with `ChildNotStopped` (exit 21).
- Startup preflight: the checkout must be under the managed root and
  `git rev-parse --show-toplevel` must equal the checkout; otherwise exit code 2. When `bind` does
  not equal the `OCTOG_SERVICE_BIND` forwarded to the child, the exit code is also 2 (RFC 0269 §4b).
  **Concurrent edits to the managed checkout are unsupported** while `run` is in progress.
- The child inherits stdout / stderr only when this process's stdout / stderr is a terminal; when
  redirected (pipe, file, systemd socket), the child's stdout / stderr are discarded. Reason: a
  healthy child keeps running after the Supervisor exits, and an inherited pipe would leave callers
  (`cargo test`, CI) waiting forever for EOF. To capture child logs, run in a terminal or have the
  process manager supervise octog directly.
- On Windows, programs in `child_command` / `rebuild_command` resolve as executables (`cargo` →
  `cargo.exe`); `.cmd` / `.bat` wrappers are not resolved; write the full path when needed.
- Ctrl+C cancellation: the Supervisor terminates the child's entire process tree within a bounded
  time (Windows `taskkill /T /F`, Unix process group), makes no rollback decision, and exits 10.
  Cancellation also applies during child termination and rebuild: it is re-checked before reset, and
  the rebuild process tree is terminated without restarting. Termination is **bounded and best
  effort**: if `kill_tree` times out, the Supervisor logs the error and still exits 10, but cannot
  guarantee the whole tree is gone — confirm no octog / cargo processes remain before retrying.

### Writing the stability anchor

The anchor is written only by an operator when the **candidate version is checked out and the stable
version is still running**; the Supervisor never writes or repairs it:

```powershell
git -C D:\octog\src rev-parse HEAD          # candidate C
octog-supervisor.exe anchor --config .\supervisor.conf
```

`anchor` performs one weak health probe against the running service (`200` + valid JSON + 40-hex
`commit` + 32-hex `boot_id`, without comparing `boot_id`), records the observed commit as S;
requires `HEAD` (C) ≠ S and `C^ == S`, then writes
`{"commit": S, "first_parent": C, "recorded_at_millis"}` via temporary file + `sync_all` + atomic
rename to `<data_dir>/supervisor/stable.json`. Any failed step writes no file and exits non-zero:

| Exit code | Meaning |
| --- | --- |
| 30 | Service did not report a valid identity (non-200, invalid JSON, `commit` is `unknown`, redirect, no response) |
| 31 | `HEAD` is already the commit reported by the service: no candidate to roll back to |
| 32 | `HEAD^` is not the commit reported by the service (or `HEAD` has no parent) |
| 33 | Git command failed |
| 34 | Anchor file write failed |

### Rollback execution and stop reasons

Only `UnhealthyBootMismatch` (received `200` valid JSON after spawn, but `boot_id` or `commit` is not
the expected one for this startup) evaluates rollback eligibility E0–E6: observed commit is not
`unknown`, anchor exists and is valid, `HEAD == anchor.first_parent`, `HEAD^ == anchor.commit`,
working tree is clean (ignored files are allowed only under `target/`), checkout is under the
managed root and is the repository root, and this run has not yet rolled back. Only when all hold
does it execute: terminate the child process tree → immediately re-check E4/E5 →
`git reset --hard <anchor.commit>` (the only write operation; never `clean`, never touch other
repositories) → exactly one rebuild (environment contains only `PATH` / `CARGO_HOME` /
`RUSTUP_HOME` / platform variables / `OCTOG_COMMIT=<anchor.commit>`, never forwards LLM keys) →
restart once with a new `OCTOG_BOOT_ID` → probe again. If healthy after restart, exit 0; otherwise
stop without further decisions. Each run performs at most one rollback, one rebuild, and one
restart.

Diagnostics are one line of JSON on stdout (RFC 0269 §9), containing only classification, reason
code, counts, durations, commit ids, boot identity, HTTP status code, exit codes, and configuration
key names; no environment variable values, tokens, prompts, model output, absolute paths, Git
stderr, or original response bodies.

| Exit code | Classification / reason | Action |
| --- | --- | --- |
| 0 | `Healthy` (first startup or healthy restart after rollback) | — |
| 1 | Supervisor infrastructure failure (cannot build runtime / HTTP client) | Check stderr |
| 2 | Invalid Supervisor configuration, unreadable file, failed preflight, or missing `OCTOG_DATA_DIR` | Fix configuration; diagnostics name keys |
| 10 | `Cancelled` | Operator Ctrl+C; child process tree terminated, no rollback decision |
| 11 | `PortOccupied`: child exited 4, or a foreign process answered on the port before spawn | Release the port or stop the old instance |
| 12 | `LeaseConflict`: child exited 3 | Data directory is held by another instance |
| 13 | `ConfigError`: child exited 2 | Fix the child's environment variables |
| 14 | `SpawnFailure` | Check the program and path in `child_command` |
| 15 | `Exited(_)`: child exited with another code | Inspect `child.exit_code` |
| 16 | `RedirectRejected`: probe received `3xx` | The process behind the port is not octog |
| 17 | `UnhealthyTimeout`: no healthy response before the deadline; child terminated | Slow startup, migration in progress, or hung; no rollback |
| 20 | `NotEligible(<E0–E6 reason>)`: identity mismatch but rollback refused | Diagnostics `reason`: `CommitUnknown` / `AnchorMissing` / `AnchorMalformed` / `HeadNotAnchorParent` / `FirstParentMismatch` / `WorktreeDirty` / `IgnoredFilesPresent` / `OutsideManagedRoot` / `RepositoryRootOutsideManagedRoot` / `GitFailure` / `RollbackBudgetExhausted` (still mismatched after restart) |
| 21 | `RollbackFailed(<reason>)`: `ChildNotStopped` (child tree cannot be terminated within bounded time), E4/E5 re-check failed after child stopped, or `reset --hard` failed | Checkout unchanged; inspect working tree and leftover processes manually |
| 22 | `RebuildFailed`: the single rebuild failed or timed out | Checkout has been reset to the stable commit, binary is still old; rebuild manually |
| 23 | `UnhealthyAfterRollback(<classification>)`: restarted child times out / redirects / other | Rolled back once, no further attempts; manual intervention |
| 24 | `UnprovableExpectedIdentity`: `HEAD` does not yield a 40-hex commit id | Checkout is not a Git repository |
| 25 | `ProtocolViolation` | Unreachable defensive branch; please open an Issue |

Port occupation, lease conflict, configuration error, spawn failure, child exit, redirect, timeout,
and cancellation **never** trigger rollback.

### Windows locked binaries and rebuild output directories

Writing the anchor means rebuilding candidate C inside the same managed checkout while stable
version S is still running. On Windows a running `octog.exe` is locked, so `cargo build` cannot
overwrite it. The repository's fixed practice is to **rebuild into a separate output directory**
rather than stopping S first. `rebuild_command` carries `--target-dir`, and `child_command` points
to the binary in that directory. Name the directory after the candidate commit and use a fresh
directory for each deployment: after the previous successful run, the stable version runs from its
own directory, and reusing the same directory hits the locked exe again.

```ini
rebuild_command = "cargo build --locked --release --target-dir D:\octog\target-<first 12 chars of C> -p octog"
child_command = "D:\octog\target-<first 12 chars of C>\release\octog.exe"
```

After a rollback's `reset --hard`, the rebuild runs from the stable commit into the directory
specified by `rebuild_command`, overwriting the pre-rollback candidate binary in that directory.
**Whether to keep the old pre-rollback binary** is an operator decision: if manual forward rollback
is needed, copy `octog.exe` from the candidate directory to outside the managed checkout (for
example `D:\octog\bin\octog-<commit>.exe`) before running `run`. `target/` is the only ignored path
E4 allows; the candidate directory lives outside the managed checkout and does not participate in
the cleanliness check.

### Validation boundary

D-01…D-11 are covered by scripted fake child processes and temporary Git repositories
(`cargo test -p octog-supervisor`); E-01 (`e01_real_checkout_end_to_end`, real octog build) is
`#[ignore]` by default. Runs on real deployment platforms are governed by the closing comment of
#222; anything not run is recorded as `NOT_RUN`.

## Verification

1. Create, query, and cancel a Task: call `POST/GET /api/tasks`.
2. Observe runtime status: `GET /api/status` returns a sanitized `RuntimeStatusMonitor` snapshot;
   `GET /metrics` serves the same snapshot as Prometheus text for scrape jobs. Neither route has
   an authenticator, so keep `/metrics` on a trusted monitoring network or behind a reverse proxy
   that enforces access control; never expose it to the public Internet.
3. Read SSE: connect to `GET /api/watchdog/events`; the event type is `task_timeout`.
4. Run the four fixed gates:

   ```powershell
   cargo fmt --all -- --check
   cargo clippy --locked --workspace --all-targets -- -D warnings
   cargo test --locked --workspace
   cargo run --locked --quiet -p octog-archcheck
   ```

## Upgrading a large task database

On the first startup that applies migration `0022`, SQLite builds two indexes on `tasks`.
The migration owns `idx_tasks_status_time` and `idx_tasks_running_creation`. A manually
created index with either name blocks the upgrade. Check for name conflicts on a copy
before upgrading. The first index orders tasks within each status by update time.
The second orders running tasks by creation time.

Migration `0021` belongs to resource lock ownership. Earlier test builds of
[octog/octog#55](https://github.com/octog/octog/pull/55) used that number for monitoring
indexes. A database created by those builds fails the migration checksum check. For a
disposable test, use a fresh data directory. To retain existing data, restore a backup
from before the test upgrade. Keep the migration history and checksum checks intact.

The migration holds a write transaction while building the indexes. Other writers may wait
or receive `SQLITE_BUSY`, and the service can take longer to become ready. Before upgrading,
back up the data directory, allow space for the indexes and temporary files, and measure the
upgrade on a representative copy. Stop other writers during the upgrade and account for
that duration in the startup probe budget. Wait for `/readyz` before resuming traffic.

## Rollback

1. Stop the process with Ctrl+C and wait for the graceful shutdown timeout
   (`OCTOG_SERVICE_SHUTDOWN_TIMEOUT_MS`, default 10 seconds). If background tasks or the HTTP server
   are forcibly aborted after that deadline, wait for aborted tasks to finish cancellation and for
   resource-release hooks to each receive another bounded budget of the same length; total shutdown
   is at most roughly 3× the timeout, and a non-zero exit code reports `ShutdownTimeout`. Size
   operations-script wait limits accordingly. This bound assumes background tasks do not perform
   synchronous blocking calls on runtime threads (blocking calls belong on dedicated threads or a
   blocking thread pool); synchronously blocked threads cannot be preempted and delay the above
   budget by their blocking duration.
2. Do not delete `OCTOG_DATA_DIR`; SQLite data, Memory, and Worktrees all live in that directory.
   Migrations are append-only and never rewrite applied versions: if the target older binary does
   not include a higher migration version already applied in the data directory, it refuses startup
   because the version is missing (`VersionMissing`, fail-closed); if an applied migration script
   was rewritten, it refuses startup due to checksum mismatch (`VersionMismatch`). Confirm the
   migration list before rollback.
3. Replace the binaries with the build artifacts from the previously accepted commit.
4. Restart with the old binaries and check `/healthz` and `/readyz`.
5. If startup reconciliation fails, stop scaling out and preserve the data directory for manual
   inspection; never replay side effects automatically.

## Known boundaries

- External container platforms, cloud deployment, TLS termination, public DNS, and load balancers:
  `NOT_RUN`.
- Real ACP Engines, real model providers, and real long-running tasks: governed by the closing
  comments of each phase's Issue; unresumed items must be recorded as `NOT_RUN`.
- This repository ships no container image; the Phase 7 contract did not approve that deliverable.

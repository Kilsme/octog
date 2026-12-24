<div align="center">

# octog

### YAML is all your agents need.

**Configuration over code. Skills over hardcoding. Agents over frameworks.**

### A native Rust Personal Agent Runtime

octog is an **Agent Runtime** written in Rust: it owns the execution lifecycle, permissions, resource locks, human approval, state persistence and crash recovery of agent runs, while agent capabilities come from pluggable Engines — an ACP Engine (external agent processes such as Claude Code and Codex CLI) or a ModelProviderEngine that calls a model directly. It is not a model SDK, and not a wrapper around a coding agent.

[![License: Apache 2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.95.0-CE422B.svg?logo=rust&logoColor=white)](rust-toolchain.toml)
[![CI](https://github.com/octog/octog/actions/workflows/ci.yml/badge.svg)](https://github.com/octog/octog/actions/workflows/ci.yml)
![Status: unreleased](https://img.shields.io/badge/status-unreleased-orange.svg)

[Spec](docs/PROJECT_SPEC.md) · [HTTP API](docs/API.md) · [Configuration](docs/CONFIGURATION.md) · [Deployment](docs/DEPLOYMENT.md) · [简体中文](README.zh-CN.md)

</div>

---

## How octog runs your agents

```mermaid
flowchart TB
    humans["Humans<br/>Set direction and priorities · Grant access and budgets · Approve what ships"]
    orchestrator["octog Orchestrator<br/>Breaks work into Tasks · Picks the Engine and compute · Starts worker sessions"]
    kanban["Task Dashboard<br/>Track and steer every session"]

    subgraph workflow["octog Workflow"]
        intake["Intake<br/>Schedule · Jira · PagerDuty · Slack · Linear · GitHub"]
        work["Agents do the work<br/>ACP Engine sandbox · ModelProviderEngine sandbox"]
        verify["Verify and review<br/>Build and test until it passes · Reviewer agent sandbox"]
        merge["Merge gate<br/>Pull request from the agent · Human engineer approves"]
    end

    context["Context layer<br/>Repo context: AGENTS.md and architecture maps<br/>Memory: personal, team, and organization, shared across every Engine"]

    humans <--> kanban
    kanban <--> orchestrator
    orchestrator --> work
    orchestrator --> verify
    orchestrator --> merge
    intake --> work
    work --> verify
    verify --> merge
    merge -.-> intake
    workflow -.- context
```

## Why octog?

## Why octog?

octog lets you:

- **🔁 Swap Engines without touching the layers above.** The ACP Engine and the
  ModelProviderEngine expose the same set of Ports. The Interactive Track and the Background Track each have a
  preferred and a fallback Engine, all selected through environment variables.

- **🔒 Keep "safety and recovery" as inspectable facts, not promises in prose.** Resource keys are
  sorted and acquired as a batch in one `BEGIN IMMEDIATE` transaction; a conflict rolls the whole
  batch back. Entering `WaitingApproval` releases the locks; on grant the Task re-acquires them,
  verifies the Worktree `HEAD` and atomically consumes a 45-second one-shot ticket. `HEAD` drift
  moves the Task to `NeedsHumanCheck`.

- **📒 Never replay a side effect.** `Executing` is committed before the external call; after a
  crash every `Executing` record becomes `Unknown` and is handed to a human. No automatic retry.

- **🗄️ Keep state in SQLite, not in memory.** Task status, `task_events` and `outbox` commit in
  one transaction, with at-least-once delivery and consumer-side idempotency by `event_id`.

- **🌐 Call it over HTTP.** The Task lifecycle API, a versioned JSON Schema, a sanitized status
  snapshot, the Watchdog SSE stream and the Inbox.

- **🛡️ Roll back a failed upgrade.** The standalone `octog-supervisor` performs one bounded run:
  it proves that the process behind the port is the one it started at the expected commit, and
  rolls back at most once when the identity does not match.

- **🔌 Opt into external signals and evolution.** Directory / feed signal sources, the Quiet
  Gate, the notice ledger, and the Skill/Tool/Core controlled evolution — assembled only when configured.

---

## Quick start

### 1. Install

octog ships no prebuilt binaries yet; build it from source. You need `git`, a Rust toolchain and a
C compiler (`sqlite-bundled`). `rust-toolchain.toml` pins **Rust 1.95.0** with `rustfmt` and
`clippy`; `rustup` installs it on the first build.

```sh
git clone https://github.com/octog/octog.git
cd octog
cargo build --locked --release
```

The binary is `target/release/octog`. The supervisor is a separate crate in the workspace and is
built on its own:

```sh
cargo build --locked --release -p octog-supervisor
```

> [!NOTE]
> The `commit` reported by `/healthz` comes from `OCTOG_COMMIT` at **build time**, not from the
> process environment at runtime. You do not need it for local runs; to pass the supervisor's
> expected-commit check, build with the full 40-character commit hash.

<details>
<summary>Windows</summary>

Build and start from PowerShell; the artifact path differs:

```powershell
cargo build --locked --release
.\target\release\octog.exe
```

- Closing a session reclaims the whole process tree with `taskkill /T /F`; the repo forbids
  `unsafe`, so no Job Object.
- The supervisor's `child_env` injects `SystemRoot` by default on Windows.
- Executable paths in the supervisor config must not contain spaces, and `.cmd` / `.bat` are not
  resolved; give the full `.exe` path.

</details>

### 2. Start the service and create your first Task

Configuration is environment-only, through `OCTOG_*`; see
[config/octog.example.env](config/octog.example.env) for a template.

```sh
export OCTOG_DATA_DIR=/var/lib/octog
export OCTOG_SERVICE_BIND=127.0.0.1:8080
./target/release/octog
```

In another terminal:

```sh
curl -s http://127.0.0.1:8080/healthz
# {"status":"ok","version":"0.1.0","commit":"unknown","boot_id":"..."}
curl -s http://127.0.0.1:8080/readyz
# {"ready":true}; 503 when storage is unavailable

curl -s -X POST http://127.0.0.1:8080/api/tasks \
  -H 'Content-Type: application/json' \
  -d '{"task_id":"task-1","created_at_millis":1766000000000}'

curl -s http://127.0.0.1:8080/api/tasks
curl -s http://127.0.0.1:8080/api/tasks/task-1
curl -s http://127.0.0.1:8080/api/status
# Prometheus text export of the same snapshot (no authenticator; keep on a trusted network):
curl -s http://127.0.0.1:8080/metrics
curl -s http://127.0.0.1:8080/api/schema/tasks
```

Cancellation goes through the Task state machine; an illegal transition is rejected:

```sh
curl -s -X POST http://127.0.0.1:8080/api/tasks/task-1/cancel \
  -H 'Content-Type: application/json' \
  -d '{"cancelled_at_millis":1766000005000}'
```

> [!NOTE]
> The Task API is a **persistent lifecycle API**, not a chat entry point. `POST /api/tasks`
> writes one `created` record: it takes no prompt, registers no work and starts no Engine.

> [!IMPORTANT]
> The service binds to loopback by default. The current code does not reject non-loopback
> addresses and has no authentication, TLS or reverse-proxy contract. Do not expose it to the
> public internet.

<details>
<summary>Configure Engines and model providers</summary>

Engine IDs have the form `<acp|llm>:<name>`. Built-in defaults apply when unset.

| Variable | Purpose |
| --- | --- |
| `OCTOG_ENGINE_CHAT` / `OCTOG_ENGINE_TASK` | Preferred Engine for the Interactive Track / Background Track |
| `OCTOG_ENGINE_FALLBACK_CHAT` / `OCTOG_ENGINE_FALLBACK_TASK` | The matching fallback |
| `OCTOG_LLM_BASE_URL` / `OCTOG_LLM_MODEL` | Model provider for the Interactive Track; set both |
| `OCTOG_LLM_TASK_BASE_URL` / `OCTOG_LLM_TASK_MODEL` | Model provider for the Background Track; set both |
| `OCTOG_LLM_PROVIDER` / `OCTOG_LLM_TASK_PROVIDER` | Only `openai` or `openai-compatible` |
| `OCTOG_LLM_API_KEY_ENV` / `OCTOG_LLM_TASK_API_KEY_ENV` | The **name** of the variable that holds the key; the key itself never appears in octog config |

```sh
export OPENAI_API_KEY=sk-...
export OCTOG_LLM_BASE_URL=https://api.openai.com/v1
export OCTOG_LLM_MODEL=gpt-4o
export OCTOG_LLM_PROVIDER=openai
export OCTOG_LLM_API_KEY_ENV=OPENAI_API_KEY
```

The variable named by `*_API_KEY_ENV` must exist in the process environment. An endpoint without a
model, or a model without an endpoint, is rejected before startup.

</details>

<details>
<summary>Subscribe to Watchdog events and read the Inbox</summary>

`GET /api/watchdog/events` streams `task_timeout` as Server-Sent Events; the payload carries only
the Task id. Each subscriber has a bounded buffer and slow consumers skip missed events. Events are
neither reordered nor replayed; resynchronize through the Task API when you need exact state.

```sh
curl -N http://127.0.0.1:8080/api/watchdog/events
```

The Inbox lists user-visible notice intents and closes or ignores one idempotently:

```sh
curl -s 'http://127.0.0.1:8080/api/inbox?limit=20'
curl -s -X POST http://127.0.0.1:8080/api/inbox/<intent_id>/close
curl -s -X POST http://127.0.0.1:8080/api/inbox/<intent_id>/ignore
```

There is no external notice channel by default; the local Inbox is the only user-visible surface.

</details>

### 3. Run one bounded upgrade with the supervisor

`octog-supervisor` is one bounded run, not a daemon. `anchor` writes the stable anchor while the
candidate is checked out and the stable version still runs; `run` starts the new version with
`env_clear()` plus an allow-list and proves with a bounded probe that the process behind the port
is the one started now at the expected commit.

```sh
# 1. Write the anchor in the managed checkout while the stable version runs
./target/release/octog-supervisor anchor --config /etc/octog/supervisor.conf

# 2. Build the candidate with the full commit hash, then start one bounded run
OCTOG_COMMIT=$(git rev-parse HEAD) cargo build --locked --release
./target/release/octog-supervisor run --config /etc/octog/supervisor.conf
```

A rollback (`git reset --hard <anchor.commit>` → one rebuild → one restart) happens only when the
new version's identity mismatches and every condition E0–E6 is provable, and at most once;
otherwise the supervisor stops with sanitized diagnostics. The required config keys are
`managed_root`, `checkout`, `child_command` and `bind`; `run` also needs `rebuild_command`. `bind`
must equal the `OCTOG_SERVICE_BIND` forwarded to the child.

Startup failures of the main service exit with `2` (configuration), `3` (data directory leased by
another instance) or `4` (listen address in use). See "Process supervisor" in
[docs/DEPLOYMENT.md](docs/DEPLOYMENT.md) for the full config table, the exit codes and
the Windows rebuild output-directory practice.

### 4. Ingest external signals (optional)

With `OCTOG_SIGNAL_SOURCES_FILE` set, octog reads signal sources, the Notification Policy and the evolution
config from one UTF-8 TOML file. The file is parsed strictly: unknown keys, missing keys and type
errors are rejected before startup.

```toml
[[signal_sources]]
id = "inbox-dir"
kind = "directory"
root = "/var/lib/octog/inbox"

[[signal_sources]]
id = "upstream-feed"
kind = "feed"
feed_url = "https://example.com/updates.xml"
urgency = "urgent"

[notification_policy]
threshold = 60
cooldown_secs = 300
```

> [!NOTE]
> The SignalMonitor, the Notification Policy, the notice ledger and evolution Skill/Tool/Core have **no HTTP
> entry**; they are reachable only in-process through the Composition's dedicated accessors. See
> [docs/CONFIGURATION.md](docs/CONFIGURATION.md) for fields, defaults and failure
> semantics.

### 5. Security and privacy

- octog **collects no telemetry**; the repository contains no reporting code.
- Logs, events and traces carry no credentials, tokens, full prompts, model output or sensitive
  paths; errors name only the key and a sanitized reason.
- Child processes start with `env_clear()` and receive only the explicit allow-list. Scoped Tokens
  are bound to a task / session and carry a TTL.
- Report vulnerabilities privately per [SECURITY.md](SECURITY.md); do not open a public issue.

---

## Extend octog

octog separates capability boundaries from safety boundaries: `contracts/` defines the Ports,
`runtime/` enforces the state machine, locks, approvals and ledger, and `adapters/` isolate
Engines, models, storage and external signals.

```
bootstrap/      config loading, composition root (the only wiring point)
  ├─ adapters/  engines(acp, llm) · mcp · storage · memory · signals · skills · worktree · gates · http · sandbox
  ├─ runtime/   interactive_track · background_track · resource_lock · approval_control · recovery
  ├─ kernel/    effort_router · tool_registry · event_bus
  ├─ domain/    task_fsm · policy
  └─ contracts/ ports · models · events · permissions · errors
```

- **Add an Engine or an Adapter**: implement a Port from `src/contracts/` and place it under the
  matching `src/adapters/` directory. Dependencies point inward only — `contracts/` depends on no
  infrastructure crate, `kernel/` and `domain/` do not depend on `runtime/` or `adapters/`, and
  SQLite appears only in `adapters/storage/`. `octog-archcheck` enforces these rules and fails CI
  on a violation.
- **Controlled evolution (RFC 0268)**: Skill Tier writes, Tool offline tool validation in Docker and
  Core core changes (a Runtime-owned worktree, four cargo gates, then human approval) are assembled
  only when `[evolution]` is configured. The Runtime contains no `git merge` / `git push` path;
  a human merges after approval.

---

## Contributing

Contributions are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md) and [AGENTS.md](AGENTS.md) (the
collaboration rules shared by AI hosts and human contributors) first, then open a pull request
using [.github/pull_request_template.md](.github/pull_request_template.md). For code changes,
open an issue first to align on the goal and its acceptance criteria.

Run these from the repository root before pushing; all must pass:

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo run --locked --quiet -p octog-archcheck
cargo run --locked --quiet -p octog-archcheck --bin octog-test-isolation
```

Language rules: code and comments are English; PR titles, bodies, commit messages, Issues and
Discussions are English; `README.md` (English) and `README.zh-CN.md` (Chinese) must stay in sync;
operation guides are English-first with `.zh-CN.md` translations; every RFC ships in Chinese and
English.

### Documentation

| Document | Content |
| --- | --- |
| [docs/PROJECT_SPEC.md](docs/PROJECT_SPEC.md) | The specification: authoritative state machine, locks, approval, ledger and recovery |
| [docs/API.md](docs/API.md) | Current production HTTP API and wiring boundary |
| [docs/CONFIGURATION.md](docs/CONFIGURATION.md) | Configuration surfaces and failure boundaries |
| [docs/DEPLOYMENT.md](docs/DEPLOYMENT.md) | Startup, verification, rollback and the supervisor |
| [docs/TROUBLESHOOTING.md](docs/TROUBLESHOOTING.md) | Startup, supervisor and rollback triage |
| [docs/DATA_LAYOUT.md](docs/DATA_LAYOUT.md) | Data directory, durable facts and cleanup prohibitions |
| [docs/EVALUATION.md](docs/EVALUATION.md) | Dev-only evaluation harness, regression datasets and immutable evidence reports |
| [docs/rfcs/](docs/rfcs/README.en.md) | Substantial design proposals |

The operation guides also have Chinese translations (`*.zh-CN.md`). The specification is currently
written in Chinese; its English translation is tracked separately.

## License

[Apache License 2.0](LICENSE).

# octog current production HTTP API

English | [简体中文](API.zh-CN.md)

This document describes the HTTP contracts that `src/bootstrap/composition_root.rs` assembles
through `build_persistent` and that are reachable on the main service Router. It answers only
"what can be called from the main service right now"; library-level contracts, evolution pipelines,
and unwired capabilities are out of scope. If this document and the source disagree, the source
wins; requirement semantics follow [PROJECT_SPEC.md](PROJECT_SPEC.md).

## Public boundary

- The service is started by the `octog` binary and configured through `OCTOG_*` environment
  variables; see [config/octog.example.env](../config/octog.example.env) for the template.
- The listen address defaults to loopback; current code does not reject non-loopback addresses, so
  deployments must ensure loopback-only binding themselves. The main service has no authenticator,
  TLS, or reverse-proxy convention; do not expose it to the public internet.
- All listed routes are reachable from the production Router. "Reachable" does not mean "real
  external integration verified"; local-process and real-external-system validation stay recorded
  as `NOT_RUN` in [DEPLOYMENT.md](DEPLOYMENT.md).

## Health

| Method | Path | Purpose | Success | Failure |
| --- | --- | --- | --- | --- |
| `GET` | `/healthz` | Process liveness and boot identity | `200` JSON: `status`, `version`, `commit`, `boot_id` | — |
| `GET` | `/readyz` | Storage-backed readiness | `200` | `503` when storage is unavailable |

`commit` comes from compile-time `OCTOG_COMMIT`; it is `unknown` when invalid or missing. `boot_id`
is generated on every boot; the Supervisor may inject it via `OCTOG_BOOT_ID`. Old probes must not
keep checking for plain-text `ok`. Startup exit codes and the data directory lease are documented in
the deployment guide.

## Task API

The Task API is a persistent lifecycle management API, not a model chat API. Creating a Task writes
only the initial `Created` record: it accepts no prompt, registers no work, and starts no Engine
call.

| Method | Path | Purpose | Request | Success | Errors |
| --- | --- | --- | --- | --- | --- |
| `POST` | `/api/tasks` | Create a Task record | `{"task_id": "...", "created_at_millis": 1766000000000}` | `201` + Task response | `422/409/503`; error body `{"error": "..."}` |
| `GET` | `/api/tasks` | List Task records | — | `200` + array | `503` |
| `GET` | `/api/tasks/{task_id}` | Read one Task | — | `200` + Task response | `404`, `503` |
| `POST` | `/api/tasks/{task_id}/cancel` | Cancel through the Task FSM | `{"cancelled_at_millis": 1766000000000}` | `200` + Task response | `422/404/409/503` |
| `GET` | `/api/schema/tasks` | Versioned JSON Schema | — | `200` + `{"api_version":"1","schema":...}` | — |

`task_id` must match `^[A-Za-z0-9][A-Za-z0-9._-]{0,254}$`; timestamps are caller-provided epoch
milliseconds. The state set is `created`, `queued`, `running`, `waiting_approval`,
`needs_human_check`, `completed`, `failed`, `cancelled`. Full fields and error enums are published
by `/api/schema/tasks`; protocol types are centralized in `src/adapters/http/protocol.rs`.

## Runtime status

`GET /api/status` returns a sanitized snapshot: Task state counts, resource keys, Engine
identifiers, and recent error classes. It contains no prompts, model output, credentials, or full
paths. A failed snapshot returns a `503` without a reason. The Background Track queue block is
currently a placeholder: its capacity is a configuration constant and its counts are always `0`.

## Metrics

`GET /metrics` serves the same sanitized snapshot in Prometheus text format
(`text/plain; version=0.0.4; charset=utf-8`): `octog_tasks_total{status}`, `octog_queue_*`,
`octog_resources_held`, and `octog_engines_{registered,preferred,fallback}{engine}`. Like
`/api/status`, it carries no prompts, model output, credentials, or paths, and it has **no
authenticator**: restrict it to a trusted monitoring network or put access control in front of it
(see `docs/DEPLOYMENT.md`). A failed snapshot returns a bare `503` (`metrics unavailable`).

## Task Watchdog SSE

`GET /api/watchdog/events` broadcasts `task_timeout` over Server-Sent Events. The payload contains
only the Task id. Each subscriber has a bounded buffer; slow consumers skip missed events, and
events are neither reordered nor replayed. Clients that need exact state must call the Task API to
resynchronize. Graceful shutdown actively ends all streams.

## Inbox

| Method | Path | Purpose | Success | Errors |
| --- | --- | --- | --- | --- |
| `GET` | `/api/inbox` | List user-visible notice intents | `200` + page | `422`, `503` |
| `POST` | `/api/inbox/{intent_id}/close` | Idempotently close one intent | `200` | `404`, `409`, `503` |
| `POST` | `/api/inbox/{intent_id}/ignore` | Idempotently ignore one intent | `200` | `404`, `409`, `503` |

The `limit` query parameter caps page size; `before_created_at_millis` and `before_intent_id` form
the cursor. Entries are ordered newest first, then by `intent_id` descending. No external
notification channel is configured by default; the local Inbox is the currently available
user-visible surface.

## Trusted-host retention orchestration

`GET /api/schema/trusted-host/retention-orchestration` returns a versioned Schema and requires no
authorization.

Protected routes are currently wired with `TrustedHostAuthorizationExtractor::Unauthorized` and
fail closed:

- `GET /api/trusted-host/retention-orchestration/audit`
- `GET /api/trusted-host/retention-orchestration/{attempt_id}/status`
- `POST /api/trusted-host/retention-orchestration/outcomes`

The middleware rejects requests before parsing the request body or query parameters; protected
routes uniformly return `401 {"error":"unauthorized"}`. This is not a toggleable demo mode: an
authenticator that maps authentication results to `Authorized` must be delivered first before hosts
can use these routes.

## Capabilities not wired to HTTP

The following capabilities can be assembled into the Composition through configuration, but have
no production HTTP entry point and no HTTP caller:

- SignalMonitor and `signal_sources`: read Feed or directory signals into Notification Policy
  and the Notice ledger.
- Evolution Skill (Skill writes), Tool (Docker tool validation), and Core (core-change Worktree +
  cargo gates).

They can only be used in-process through dedicated Composition accessors. Tool depends on real
Docker; Core's real cargo-gate tests default to `#[ignore]`. Their security boundaries follow
[PROJECT_SPEC.md](PROJECT_SPEC.md) and [DEPLOYMENT.md](DEPLOYMENT.md); they must not be reverse
engineered into automatic triggers from HTTP semantics.

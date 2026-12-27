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

At startup the service checks the shape of all stored task rows in groups and parses each
status. A failed check prevents startup. After startup, `/readyz` checks the expected columns
and reads at most one task, the first in primary key order. An empty table is ready.
The probe does not check the remaining history, other tables or indexes. Stored timestamps
may be zero for legacy or internal records.

## Task API

The Task API is a persistent lifecycle management API, not a model chat API. Creating a Task writes
only the initial `Created` record: it accepts no prompt, registers no work, and starts no Engine
call.

| Method | Path | Purpose | Request | Success | Errors |
| --- | --- | --- | --- | --- | --- |
| `POST` | `/api/tasks` | Create a Task record | `{"task_id": "...", "created_at_millis": 1766000000000}` | `201` + Task response | `422/409/503`; error body `{"error": "..."}` |
| `GET` | `/api/tasks` | List Task records | — | `200` + array | `503` |
| `GET` | `/api/tasks/{task_id}` | Read one Task | — | `200` + Task response | `422/404/503` |
| `POST` | `/api/tasks/{task_id}/cancel` | Cancel through the Task FSM | `{"cancelled_at_millis": 1766000000000}` | `200` + Task response | `422/404/409/503` |
| `GET` | `/api/schema/tasks` | Versioned JSON Schema | — | `200` + `{"api_version":"1","schema":...}` | — |

For creation, lookup and cancellation, `task_id` must match `^[A-Za-z0-9][A-Za-z0-9._-]{0,254}$`.
It cannot contain `__` or whitespace, including a trailing newline.
Supply integer epoch milliseconds from `1` through `9223372036854775807` inclusive.
The states are `created`, `queued`, `running`, `waiting_approval`, `waiting_children`,
`needs_human_check`, `completed`, `failed` and `cancelled`. Resolve `#/$defs/create_request`
or `#/$defs/cancel_request` against the `schema` object returned by `/api/schema/tasks`.
Protocol types and error codes are defined in `src/adapters/http/protocol.rs`.

**API v1 schema compatibility.** The published JSON Schema now rejects IDs containing
`__` and timestamps above `9223372036854775807`. The create and cancel definitions previously
listed only required fields. Both definitions reference the same root properties so their
constraints stay in sync. Clients that refresh cached schemas or regenerate validators may
reject these inputs locally. The HTTP validation rules, response codes and API version are unchanged.

## Runtime status

`GET /api/status` returns a sanitized snapshot: Task state counts, resource keys, Engine
identifiers, and recent error classes. It contains no prompts, model output, credentials, or full
paths. A failed snapshot returns a `503` without a reason. The Background Track queue block is
currently a placeholder: its capacity is a configuration constant and its counts are always `0`.

In ascending `(created_at, id)` order, `current_task_id` is the last running task.
Among failed tasks with the greatest `updated_at`, `recent_failed_task_id` is the first
in that same order. An ID is `null` when no task matches or the selected legacy ID
exceeds 255 bytes. Counts and the most recent failure time still include these tasks.
Stored IDs must be nonempty printable ASCII. Legacy IDs such as `legacy__child`
can appear in lists and monitoring even though new requests reject them. Upgrades
preserve those IDs and their references. If storage is unavailable or any group fails
validation, both `/api/status` and `/metrics` return `503` without exposing the row or storage error.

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

The watchdog publishes only committed timeouts. If a task has changed or disappeared since
the scan, the watchdog skips it silently. An operation still executing or an unknown outcome
awaiting review also prevents a timeout. The watchdog continues through later tasks and emits
one tracing warning per affected sweep with separate counts for the two operation guards.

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

## Operation review

`POST /api/operations/{operation_id}/review` requires a per-request grant from a trusted host.
The standalone binary returns `401` before reading the body or accessing storage. A host built
with `build_persistent_with_review_host` must authenticate the operator, authorize the exact
operation, generate the review ID and timestamp, and verify the evidence against the original
Task, Attempt, tool and argument digest. The host owns any browser session and CSRF protection.

Send an `application/json` object (up to 8192 bytes) with exactly these fields and no query.

```json
{"outcome":"ConfirmedSuccess","evidence_type":"ReadOnlyExternalQuery","evidence_ref":"ev-93f61c78d4814896b7e6702a92a2bce1"}
```

Evidence types are `ReadOnlyExternalQuery`, `IdempotentResultQuery` and `HumanVoucher`.
Supply a registered reference or digest only. References, host reviewer IDs and review IDs
use 1–512 ASCII letters, digits or `-_.:@` characters. The `system:` identity prefix is reserved.
`ConfirmedSuccess` queues the Task for normal checks. `ConfirmedFailure` and `ManuallyClosed`
cancel it. A review preserves `Unknown` and updates `review_status` without replaying the call.

A committed review returns `204` with no body. Errors return a single `error` field with
`unauthorized` (401), `not_found` (404), `review_conflict` (409), `invalid_request` (422)
or `service_unavailable` (503). A concurrent review can win only once. Another executing
or unreviewed unknown operation on the same Task blocks all three outcomes.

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

<!-- Copyright (c) 2026 octog Authors. -->
<!-- SPDX-License-Identifier: Apache-2.0 -->

# Failure detection, recovery, supervision, and rescheduling

English | [简体中文](RECOVERY_BOUNDARIES.zh-CN.md)

octog separates four responsibilities that are easy to conflate:

**Failure Detection ≠ Process Reaping ≠ Task Recovery ≠ Task Rescheduling.**

[PROJECT_SPEC.md](PROJECT_SPEC.md) is the normative source for state transitions, transaction
boundaries, locking, the operation ledger, and recovery rules. This document maps how those rules
divide responsibility across the current components; it adds no new behavior.

## Responsibility split

| Responsibility | Component | Owns | Must not |
| --- | --- | --- | --- |
| Failure Detection | `TaskWatchdog` (`src/runtime/watchdog.rs`) | Scan persisted Task rows; move an expired `Running` Task to `Failed` through the state machine | Kill a process, create an Attempt, start a worker |
| Recovery decision | Startup reconciliation (`StartupReconciliation` / `SqliteStartupReconciliation`) and the ledger rules | Convert unresolved Operations (`Executing` → `Unknown`), apply the Task recovery table, stop on uncertain side effects | Replay an `Unknown` Operation, infer success or failure |
| Process supervision | `crates/octog-supervisor` (the octog service process) and the ACP Engine adapter (worker process trees) | Boot identity, health probe, bounded rollback of the service; start, stop, and reclaim a worker process tree | Decide whether a Task should be retried; write Task/Operation facts (the Supervisor crate has no runtime dependency) |
| Rescheduling | Orchestrator (`SubTaskOrchestrator`, `src/runtime/orchestration.rs`) and the dispatch path | Create a new Attempt, rebuild the execution binding, pick the harness, enforce mutual exclusion and fencing, spawn the worker | Manage OS processes directly, treat an expired lease as proof that the old worker stopped |

The separation is enforced structurally, not only by convention: `crates/octog-supervisor` cannot
depend on the root package `octog`, `sqlx`, or protocol SDKs, and no product crate may depend on it
(RFC 0269 §11, archcheck rules R1–R4), so the Supervisor cannot read or write Task/Operation
facts even at the type level.

## The recovery chain in octog

```text
TaskWatchdog (background loop, production-wired)
   |  read expired Running tasks in pages and recheck status and update time before failing each task
   |  in one BEGIN IMMEDIATE transaction: status + task_events + outbox
   v
Failed / task.timeout event + outbox row + SSE task_timeout

Startup reconciliation (runs once at startup in build_persistent)
   |  Pending Operation -> reschedule only if provably not dispatched
   |  Executing Operation -> Unknown (never replayed)
   |  Running + Executing/Unknown Operation -> NeedsHumanCheck
   |  Running without uncertain side effects -> Queued
   |  cleanup: expired locks, orphan approvals, old tokens, outbox retry
   v
Persisted recovery result; no in-memory notification is required to survive a restart

Orchestrator (new Attempt path)
   |  mutual exclusion: old Attempt must be terminal or confirmed stopped and fenced,
   |  otherwise Busy (immediate, non-blocking)
   |  new Attempt: new execution binding, new fencing_token, new Scoped Token
   |  OperationRecord = Executing committed before the worker is started
   v
New worker
```

Worker process reclamation is owned by the ACP Engine adapter for a live worker (process
group / `taskkill /T /F`, `env_clear()` plus an allow-listed environment — AGENTS.md invariant 8)
and by the cancel cascade for Phase 23 child Tasks: resources are retained until the old Attempt
is terminal and its worker stop is confirmed; an unconfirmed stop goes to `NeedsHumanCheck`
(RFC 0006 §2.4).

## Safety invariants at the handoff

- **Stop or fence before takeover.** A new Attempt may only be dispatched after the previous
  Attempt is terminal or reliably stopped and fenced; otherwise dispatch returns `Busy`
  immediately. An expired lease is never proof that the old worker stopped (RFC 0006 §2.2).
- **Fencing on the data plane.** Worker data-plane writes (state writes, tool authorization, side
  effects) check the monotonically increasing `fencing_token`, so a stale worker cannot commit
  results even if it has not exited yet. RFC 0006 §2.2 also defines a control-plane
  `orchestrator_epoch` for the `NeedsHumanCheck` transition, cancel propagation, `ask_timeout`,
  and startup reconciliation cleanup; that mechanism is contract text only — it has no
  implementation in `src/` or `migrations/` as of Phase 23 — and is not described here as an
  enforced invariant.
- **No inherited authority.** A new Attempt gets a new engine binding, session/checkpoint
  context, `fencing_token`, and Scoped Token; the previous Attempt's tokens, permission context,
  and dispatch credentials are not transferred (spec §8.4, RFC 0006 §2.2).
- **Ledger before side effects, never auto-replay.** Every external side effect commits an
  `Executing` `OperationRecord` before the call; after a restart an `Executing` row becomes
  `Unknown` and the owning Task goes to `NeedsHumanCheck`. `Unknown` is never replayed
  automatically (spec §11.4, §12).
- **Persisted state, not in-memory events.** Recovery reads persisted Task, Attempt, Operation,
  and dispatch rows; an in-memory timeout notification (the SSE feed) is an observer, not the
  recovery trigger. Reconciliation is idempotent across repeated startups (spec §12.3).

## What octog deliberately does not do

- There is no autonomous Recovery Manager that auto-retries failed work. After a restart, child
  Tasks found in `Queued` move to `NeedsHumanCheck` and are not replayed (RFC 0006 D3). Resuming
  is an explicit, audited human decision (`NeedsHumanCheck → Queued`, spec §8.2).
- `TaskWatchdog` does not kill processes and does not create a new Attempt; it only performs the
  timeout transition and emits the event.
- `octog-supervisor` supervises the octog service process (boot identity, health, bounded
  rollback), not worker processes. Worker process tree reclamation lives in the ACP Engine
  adapter, not in the Supervisor crate.
- The Phase 23 orchestration pieces (`SubTaskOrchestrator::spawn_worker`, `enforce_drift`, and
  the review coordinator) are library-level and assembled; they are not yet wired into a brain
  turn. Real ACP harness behavior is `NOT_RUN`.

## Where the contracts live

| Topic | Source |
| --- | --- |
| Process Supervisor vs TaskWatchdog separation | `PROJECT_SPEC.md` §2.1; RFC 0269 §10–§11 |
| Task / Attempt / Session / Operation separation; retry creates a new Attempt | `PROJECT_SPEC.md` §8.4 |
| State machine and legal edges | `PROJECT_SPEC.md` §8.2; `src/domain/task_fsm.rs` |
| Side-effect ledger and `Executing` ordering | `PROJECT_SPEC.md` §11.4–§11.5 |
| Crash recovery and startup reconciliation | `PROJECT_SPEC.md` §12 |
| Attempt mutual exclusion, fencing, two-plane isolation, restart recovery | RFC 0006 §2.2, §2.4 |
| Supervisor rollback, exit classification, isolation rules | RFC 0269 §4–§11 |
| Watchdog SSE endpoint | [API.md](API.md) |

## Verification boundary

This document describes contracts and the wiring that current source implements. It does not
claim live end-to-end validation: the Phase 23 orchestration slices are library-level and real
ACP harness behavior is `NOT_RUN`; see the closing comments of the corresponding Issues for the
exact SHA and PASS / PARTIAL / NOT_RUN record.

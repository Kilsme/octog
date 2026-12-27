---
title: "RFC 0006: Phase 23 — Declarative Agents, Harness Plugins, MCP/Skills and Sub-session Orchestration"
description: "Phase 23 proposal: declare an agent with a directory-level YAML file, model every sub-agent as a persisted child Task with parent/child lineage, dispatch it through the octog governance chain (permissions, ledger, tickets, worktrees, crash reconciliation), and accept against examples/polly changed only on whitelisted keys."
---

English | [简体中文](0006-phase23-declarative-agent-orchestration.md)

- Proposal Name: `phase23_declarative_agent_orchestration`
- Start Date: 2026-12-22
- RFC PR: [octog/octog#6](https://github.com/octog/octog/pull/6)
- Design Discussion: [octog/octog/discussions/2](https://github.com/octog/octog/discussions/2)

# Summary

This RFC defines Phase 23: octog becomes a **meta-harness** — a directory (`config.yaml` + `agents/*/config.yaml` +
`skills/<slug>/SKILL.md`) declares an agent, and octog owns dispatch, governance, recovery and audit. The brain does not
write code itself; it delegates work to sub-agents running on different harnesses. Every sub-agent is a **persisted child
Task** with parent/child lineage that reuses the existing Task-level approval, resource locks, Scoped Tokens, Operation
Ledger and startup reconciliation.

Delivery goal: run the upstream `examples/polly` (a multi-agent coding orchestrator) on octog with **zero changes outside
the whitelisted keys**.

The RFC has three parts, none of which leaves open options:

1. **Decision**: the settled architecture choices (D0–D9) and the security/dependency decisions.
2. **Contract**: state transitions, transaction boundaries, recovery rules, security constraints and acceptance tests (T1–T8).
3. **Prerequisite**: Gate 0 measurements, the repository engineering items that must land before coding, and the delivery
   slice order.

This RFC carries its spec revision in the same PR (spec §16 gains Phase 23, §17 gains its test matrix, §8 state machine
and Session reuse boundary are amended); see “Spec revision”. Merging this RFC does not mean Phase 23 is scheduled,
implemented or accepted.

# Context

## Motivation

polly keeps its orchestration in prompts and skills: cross-vendor review, never merging, one worktree per task and a
per-turn dispatch cap all rely on the model behaving. octog's added value is turning the decidable parts of that into
runtime invariants — transactions, permission enforcement points, the ledger and crash recovery. Conversely, octog today
lacks three things, which is why “an agent described by one YAML file” cannot run.

## Current-state evidence

The following facts were verified on `main@c7813ba` (the Discussion was written against `main@dd939b1`):

| Current state | Evidence |
| --- | --- |
| The production `PermissionHandler` is `DenyAllTools`; every tool call fails closed | `src/bootstrap/composition_root.rs:847` |
| MCP `execute_tool` returns “tool execution is not configured in this phase” | `src/adapters/mcp/server.rs:368` |
| ACP presets are only `claude-code` and `codex`, a compile-time slice with no custom harness entry point | `src/adapters/engines/acp/preset.rs:71` |
| `SessionOptions` has only `track` / `workdir` / `effort` / `model`: no agent identity, prompt, tool surface or policy | `src/contracts/ports.rs:41` |
| The existing ACP adapter does not use the SDK's `NewSessionRequest.system_prompt` / `mcp_servers` | `src/adapters/engines/acp/mod.rs` (no references) |
| `SkillFilePort` only serves the Evolution L1 write side; the Phase 20 Inbox is a notification ledger for external signals, not a sub-agent result inbox | spec §14.1, RFC 0246 |

Conclusion: there is no execution chain (the brain cannot be prompted, tools are denied or lack ledger binding), no
orchestration layer (child sessions have nowhere to live), and the concurrency model differs (polly is “dispatch, end the
turn, wake on completion”; existing engines run one turn synchronously).

# Goals / Non-goals

## Goals

- Directory-level YAML (`spec_version: 1`) compiled into an immutable `AgentSpec` with fail-closed validation.
- The `sys_session_*` backend: child Task dispatch, named follow-up, inbox, cancel, history and roster readiness report.
- Mechanise polly's hard rules: worktree isolation, immutable reviewer snapshots, cross-vendor review, no merge path,
  dispatch quota.
- No automatic replay and no second write after a crash; an auditable human-check path.
- Acceptance: `examples/polly` changed only on whitelisted keys, orchestrating once two harnesses (claude-code, codex)
  are ready.

## Non-goals

- Web UI, Kanban, upstream `extensions`, cross-harness memory, cloud sandbox, native TUI takeover.
- The upstream `function` tool type (`tools/python/` local code).
- Hand-written adapter protocols for harnesses without an upstream ACP bridge.
- Guaranteeing installation of additional harnesses; only `claude_code` and `codex` are supported workers.
- Merging: octog is the only release authority, but the orchestrator exposes no merge tool; a human merges.

# 1. Decision

## 1.1 Layering

This phase introduces **3 functional layers + 1 mechanism + a governance enhancement set**:

| Item | Responsibility | New contracts / ports (proposed names) | Location |
| --- | --- | --- | --- |
| **F1 Declaration and policy compilation** | Read the agent directory → validate → immutable `AgentSpec`; reference integrity; octog named-policy compilation; controlled `SessionOptions` extension | `AgentSpec`, `AgentSpecSource`, `AgentRegistry` | `contracts` (value types / ports), `kernel` / `domain` (pure validation), `adapters` (files + YAML), `bootstrap` |
| **F2 Sub-session orchestration** | Persisted child Tasks + lineage; `sys_session_*` backend; dispatch mapping; crash reconciliation; inbox read model; quota; cancel cascade | `SubTaskLineage`, `SubTaskRepository`, `AgentInbox`, `DispatchQuota` | `contracts`, `domain`, `runtime`, `adapters` (SQLite migration, worktree), `bootstrap` |
| **F3 Skill read side** | Discover and load `skills/<slug>/SKILL.md` | `SkillCatalog` | `contracts`, `runtime` (prompt assembly), `adapters/skills` |
| **M Harness integration (mechanism, not a layer)** | `spec → AcpEngineConfig` assembly; alias mapping; harness plugin (manifest + launcher); readiness probing | `HarnessDescriptor`, `HarnessPluginSource`, readiness types | `contracts` (descriptor value type), `adapters/engines/*`, `bootstrap` |
| **G Governance enhancements (cross-cutting)** | Reuse Task-level approval / locks / tickets / tokens / ledger / startup reconciliation; add operator standing authorization, approval timeout, crash ownership cleanup, cancel cascade, inbox idempotency | `[agent_defaults]` standing-authorization type; `ask_timeout` in ApprovalGate | `contracts`, `kernel`, `domain`, `runtime`, `adapters/storage/sqlite` migration |

F1 in detail:

- The input is a directory: `<agent>/config.yaml` + `<agent>/agents/<peer>/config.yaml` + `<agent>/skills/<slug>/SKILL.md`.
- The full field set: `spec_version`, `name`, `description`, `spawn`, `executor`, `prompt`, `async`, `cancellable`,
  `timers`, `tools`, `guardrails`; `os_env` keeps only `cwd`. Unknown fields and unknown enum values are validation errors
  that report the exact path.
- `spec_version` accepts only `1`; every `tools.agents` entry must have a matching `agents/<name>/config.yaml`;
  only `spawn: true` registers `sys_session_create`; `harness` must resolve through M; `tools` supports only `mcp` and `agent`.
- Rejected semantics (`sandbox: none`, `yolo`, function policies, `config_path` custom sub-agents, `terminals`)
  **are not in the schema and have no type representation**; they can only be rejected as unknown keys.
- YAML parsing appears only in `adapters`; `contracts` / `kernel` handle pure values only (Ports purity is unchanged).

F3 and the Evolution L1 write side (`SkillFilePort`) are two separate paths and are not mixed; `SkillCatalog` is read-only
and reuses the existing directory and path validation.

## 1.2 Decision record (D0–D9, settled)

| # | Decision |
| --- | --- |
| **D0 Plugin and EngineKind** | No new `EngineKind` variant. A harness plugin is only a data source for the ACP launcher; the only transport is `acp-stdio`; plugin id ≠ engine id; no self-invented execution protocol. Discovery ≠ trust ≠ enablement. |
| **D1 Naming and alias compatibility whitelist** | Kernel and config fields always use octog names; upstream Python module paths are never compatibility policy IDs; the adapter maps external harness names. The **alias compatibility whitelist** admits exactly three paths — `executor.type`, `executor.config.harness`, `executor.config.smart_routing_harness` — and must not be widened to all of `executor.config`. It is independent of the **acceptance diff whitelist** in §2.7: the former governs which upstream keys the adapter maps, the latter governs on which keys `examples/polly` may differ from upstream. |
| **D2 Sub-session state machine** | Add `WaitingChildren`: `Running → WaitingChildren → Queued → Running(new Attempt) → Completed/Failed`. A child finishing ≠ the parent finishing; a child failure does not necessarily fail the parent and must wake the parent brain to decide; every descendant must be terminal before the parent reaches `Completed`. |
| **D3 Restart and recovery** | After a restart, child Tasks in `Queued` move to `NeedsHumanCheck` and are never replayed automatically. Human confirmation → `Queued` must be audited and idempotent, must not overwrite the original Operation record, and must keep the recovery reason. |
| **D4 Follow-up, mutual exclusion and fencing** | Named follow-up prefers ACP session resume; without it, checkpoint → summary → selected events → new session. A `send` to a running session returns `Busy` immediately. Each Attempt carries a monotonically increasing fencing token that constrains the worker data plane; control-plane writes are checked against an orchestrator epoch. |
| **D5 Dispatch quota** | `spawn_bounds` counts per **parent Attempt** (a new Attempt resets it; re-entry within the same Attempt does not) and covers both `sys_session_send` and `sys_session_create`. |
| **D6 Worktree isolation** | The dispatch layer creates the worktree and injects it into the worker context, reusing it idempotently per Task/Attempt; `git worktree` is not banned at the shell layer. Main-workspace isolation relies on the execution directory, file permissions and runtime resource isolation. |
| **D7 Cross-vendor review** | The vendor is declared by the engine registry (harness vendor and model vendor are recorded separately; cross-vendor review uses the model vendor). Same vendor warns by default and requires explicit operator release; when no other vendor is available, only an operator-authorized downgrade is allowed, fully audited. |
| **D8 Inbox model (option B)** | Reuse the existing outbox/Notice storage, adding a `parent_task_id` addressing column and an idempotency key as a read model; no new storage. The wake-up scheduler only coalesces parent wake-ups and never re-enqueues per notification. |
| **D9 Product entry** | P0 provides only the `octog run <dir> <goal>` CLI, which calls the same Application/Orchestrator interface a future HTTP entry would use. |

Sub-session semantics under D2:

- Every sub-agent is a persisted child Task with `parent_task_id`, `root_task_id` and a `(parent_task_id, title)` unique
  slot; governance keys stay Task-level and no holder dimension is introduced.
- Named follow-up = a new Attempt of the same child Task: `sys_session_send(agent, title, …)` creates the child Task on
  first use, and later calls with the same `(agent, title)` continue it; alternatively address it by `session_id`
  (restricted to the caller's descendants).
- Appending messages to a **running** child session is not supported (it conflicts with spec §8.4, Session bound to
  Attempt) and returns `Busy`.
- Cancel only applies to descendants; the aggregate root is `root_task_id`.
- `purpose` is one of `implement` / `review` / `explore` / `search`; `review` and `explore` are read-only.

The alternative for D8 — “the scheduler consumes the outbox and re-enqueues per roster” (option A) — is rejected: it
turns “trigger one brain turn” into “re-enqueue once per notification”.

## 1.3 Security and dependency decisions

- **Reject `yolo: true` / `permission_mode: auto`**: no type representation, rejected at validation. Unattended fan-out
  relies on operator standing authorization declared in `[agent_defaults]` by `(purpose category, tool scope, TTL)`, plus
  a 45-second one-shot ticket issued and consumed at execution time (spec §10.3 step 13; the spec's 45 seconds governs, and the 30 seconds in the Discussion draft is not adopted).
- **YAML crate**: `yaml_serde` (0.10.7, maintained by the YAML organization, declared MSRV 1.82, MIT OR Apache-2.0),
  semantically identical to `serde_yaml` (duplicate keys are errors, tags are kept, merge keys need an explicit
  `apply_merge()`); `noyalib-serde-yaml` is the fallback only. `noyalib`'s native API silently applies last-wins to
  duplicate keys and `serde-saphyr` silently drops unknown tags by default; neither satisfies fail-closed.
- **MCP and harness are two boundaries**: a harness plugin only feeds the ACP executor; an MCP server is tool
  integration, not a harness. `SessionOptions.mcp_servers` only names tool servers to mount into an ACP session.
- **P23-A delivers the internal interface**: the Application/Orchestrator internal calling interface and an execution
  entry callable from integration tests land in P23-A; `octog run` is a CLI shell over that interface (D9) and never
  implements orchestration itself.

## 1.4 Harness integration mechanism details

- `HarnessDescriptor`: stable harness id + aliases, transport (`acp-stdio` only), `command` / `args`, environment variable
  allowlist, capabilities (system prompt support and its mode, MCP injection), readiness probe.
- Built-in harnesses: the ACP presets (`acp:claude-code`, `acp:codex`) and the LLM provider engine (`llm:*`).
- Compatibility aliases (polly's 2 worker names and the brain must resolve): `claude-sdk`, `claude-native`,
  `codex-native`.
- Mapping: `claude-native` → `acp:claude-code`; `codex-native` → `acp:codex`; `claude-sdk` (the brain) →
  `acp:claude-code` (verified in Gate 0).
- Readiness report: `sys_session_get_info.configured_harnesses` returns the 2 agreed worker keys
  (`claude-native`, `codex-native`).
  The boolean is only the compatible surface; octog returns a structured status with a machine-readable reason, and
  `false` must map to a concrete failure category (`"binary-missing"` / `"needs-auth"` / `"version-too-low"`, extended by
  RFC 0057 with `"mode-unsupported"` / `"isolation-unsupported"` / `"attestation-failed"`). A failed
  readiness probe only makes that harness unselectable; it does not fail `AgentSpec` static validation. The brain's own
  harness is not among the 2 keys; if the brain is not ready, `octog run` fails immediately.
- A single bad plugin is quarantined (load error recorded, skipped) and does not affect other harnesses.
- Capabilities are declared per engine: `systemPrompt` `override` (claude) and `append` (codex) are declared separately;
  no common mode is assumed.

## 1.5 Required tool surface

| Tool | First version |
| --- | --- |
| `sys_session_send`, `sys_session_create`, `sys_read_inbox`, `sys_session_get_history`, `sys_session_get_info`, `sys_cancel_task`, `sys_os_shell` | P0 |
| `sys_list_models`, `sys_advise_models`, `sys_timer_set`, `sys_terminal_launch` | P1 (polly's prompt says "if available"; `terminals` is rejected at validation in P0) |

`sys_session_create` can only start an operator-admitted agent by id; `config_path` custom sub-agents are rejected
(an agent expanding its own privileges). Both bridges discover `sys_*` lazily (ToolSearch / lazy load), so acceptance
cannot rely on the start-up tool list.

# 2. Contract

## 2.1 `WaitingChildren` transitions and coalescing

| Current state | Condition | Next state |
| --- | --- | --- |
| `Running` | The brain's turn ends with non-terminal descendants | `WaitingChildren` |
| `WaitingChildren` | A child Task fails | `Queued` (wake the brain, new Attempt; the brain decides what follows) |
| `WaitingChildren` | A child Task completes and all descendants are terminal | `Queued` (wake the brain, new Attempt) |
| `WaitingChildren` | A child Task completes while other descendants are non-terminal | Stays `WaitingChildren` (the event still enters the inbox) |
| `WaitingChildren` | The parent Task is explicitly cancelled | `Cancelled` (cancel propagates to non-terminal descendants) |
| `WaitingChildren` | Wait timeout or descendant state reconciliation anomaly | `NeedsHumanCheck` |

- **No human-resume entry**: `WaitingChildren → Queued` is triggered only by the two child terminal events in the table.
  Human intervention goes through the wait timeout or a reconciliation anomaly into `NeedsHumanCheck`, and then to `Queued`
  under the existing spec rule (a human decision to resume plus re-validation).
- **Wake-up coalescing**: when several child Tasks reach a terminal state in the same batch, `(parent_task_id,
  parent_attempt_id)` is the idempotency key and produces exactly **one** wake-up event; the parent moves
  `WaitingChildren → Queued` only once. Later notifications stay in the inbox for the new Attempt to read.
- **A child Task entering `NeedsHumanCheck` is not terminal** and does not wake the parent brain; the parent stays in
  `WaitingChildren` and keeps waiting for the other descendants. Only a child terminal event, an explicit parent cancel
  or the parent wait timeout triggers a parent transition, so a sibling failure never wakes the parent by mistake.
- **Locks and tokens**: `WaitingChildren` is a suspended state in which the parent Attempt has ended. Entering it releases
  all of the parent Task's resource locks; waking still follows the existing `Queued → Running` rule, with the Scheduler
  re-acquiring the locks and starting a new Attempt; the ended Attempt's Scoped Tokens and fencing token are invalid and
  are not inherited by the new Attempt.
- **There is no direct `WaitingChildren → Completed` edge**: the suspended state has no execution authority and cannot run a brain turn. The parent Task can only complete (requiring all descendants terminal) inside the woken new Attempt, through the existing `Running → Completed`; if descendants are still non-terminal, the Task returns to `WaitingChildren` when the brain turn ends.
- **Boundary semantics**: a timeout ≠ the worker has stopped; a cancel request ≠ the cancel completed. Entering
  `NeedsHumanCheck` keeps descendant state, Attempts and Operation records; resources are released only after the stop
  is confirmed.

## 2.2 Transaction boundaries and fencing

- **Dispatch quota and creation**: child Task creation and the `spawn_bounds` decrement must happen in the same
  `BEGIN IMMEDIATE` transaction; concurrent spawns cannot exceed the cap, and neither a new process nor a restart can
  bypass it.
- **Ledger before external side effects**: every write, remote call and dispatch (`sys_session_send` / `sys_session_create`)
  must first write the `OperationRecord` as `Executing` and persist the `dispatch → (task_id, session_id, engine_id)`
  mapping, and only then start the child session/process.
- **Startup reconciliation**: the dispatch mapping joins StartupReconciliation. After a restart, a child Task found in
  `Queued`, or an Operation still `Executing`, becomes `Unknown` / `NeedsHumanCheck`, is never replayed automatically,
  and the parent inbox receives a “needs human check” notice.
- **Attempt mutual exclusion**: at most one Attempt per Task holds execution authority at any moment. Before a new Attempt
  is dispatched, the previous Attempt must be terminal or reliably stopped and fenced; otherwise return `Busy`
  immediately (an explicit safe failure, never a blocking wait). An expired lease does not prove the old worker stopped.
  Gate 0 showed that the claude bridge lets two processes drive the same session concurrently, so mutual exclusion and
  fencing must be built by octog.
- **Two-plane isolation**: the worker data plane (state writes, tool authorization, side effects) checks the increasing
  `fencing_token`; control-plane writes (`NeedsHumanCheck` transition, cancel propagation, `ask_timeout`, startup
  reconciliation cleanup) check the `orchestrator_epoch`.
- **Acp ↔ Llm switches must rebuild the execution binding**: the new Attempt gets a new engine binding,
  session/checkpoint context and fencing token; the old Attempt's tool tokens, permission context and dispatch
  credentials are not inherited. Checkpoints/summaries migrate only as input data, never as authorization.
- **Ledger order**: the Operation Ledger does not require global serialization of side effects across all Tasks. Within
  one parent Task, dispatch, child Task creation, completion notification and inbox reads must have a comparable causal
  order; across Tasks only the database monotonic order is kept for audit display and is not an execution-order constraint.

## 2.3 Operator standing authorization

Standing authorization never bypasses the `PermissionHandler`; it is a policy source that repeatedly issues one-shot
tickets, not an execution credential.

1. **Issuance scope**: each authorization binds the authorizing principal, the agent or harness id, the purpose category
   and the exact tool/action set, and records the Task/Attempt context at issuance; different Tasks/Attempts do not
   share an authorization instance.
2. **Bundles can only tighten**: the tool set is a subset, the purpose category is the same or narrower, the TTL is the
   same or shorter, approval/isolation constraints are the same or stricter; adding tools, widening purpose, extending
   the TTL or disabling mandatory approval is forbidden. The validator fails closed.
3. **Revocation/expiry**: once an authorization is revoked or expires, issued but unconsumed one-shot tickets become
   invalid at the next authorization checkpoint; consumed side effects already in `Executing` are not rolled back
   automatically — they are reconciled through the ledger and Drift Check, and anomalies go to `NeedsHumanCheck`.
4. **Mandatory approval always wins**: forced-approval policies such as the `blast_radius` disaster set (force-push,
   `rm -rf /`, reset to a remote ref) override standing authorization, which may not relax, replace or bypass them.
5. **Purpose categories**: the first version uses a flat set with mechanical validation; introducing a hierarchy or a
   “narrower” partial order requires an explicit containment definition and validation algorithm.

## 2.4 Approval timeout, cancellation and crash recovery

- **`ask_timeout` uses a persisted wall-clock deadline** that keeps counting across restarts and downtime; on restart an
  expired approval goes straight to `NeedsHumanCheck` and the wait is not reset. The unit conversion of
  `guardrails.ask_timeout` must match the upstream semantics.
- **Completion condition for cancelling a parent Task**: every non-terminal descendant's Attempt is terminal and its old
  worker process tree is confirmed stopped; until then no worktree is deleted and no lock/ticket is reclaimed. A
  descendant whose stop cannot be confirmed or times out goes to `NeedsHumanCheck`, and the parent Task also enters a
  human-check state. The cancel cascade only reaches descendants; a child failure never auto-cancels siblings.
- **After a worker crash, while the process is alive or its stop is unconfirmed**: keep locks, tickets, worktree and
  dispatch records; the Operation stays `Unknown` and nothing is re-dispatched. Only after the old Attempt is terminal,
  the stop is confirmed and fencing is complete may a new dispatch path follow a human confirmation.
- **Restart recovery**: cancel-propagation and reclamation progress are preserved; child Tasks in `Queued` move to
  `NeedsHumanCheck` after a restart (D3). Human confirmation → `Queued` must be audited and idempotent.
- **Inbox idempotency**: messages consumed but not yet handled by the orchestrator are deduplicated by
  `(parent_task_id, idempotency key)`.
- A parent timeout stops descendant workers first and reclaims resources afterwards.

## 2.5 MCP tool governance boundary

**An MCP server that can produce external side effects must never be mounted for direct execution by an ACP harness.**
Gate 0's MCP stdio stub proves protocol reachability only; it does not prove a direct harness call passes through the
`PermissionHandler`, the Operation Ledger, one-shot tickets or recovery reconciliation.

1. **The only execution surface for governed tools**: every MCP tool with external side effects, writes, remote calls or
   approval/quota/ledger requirements must be called through an octog-controlled MCP proxy / tool boundary, in this
   order: authorization → `operations(Executing)` → upstream call → terminal write-back. An `Executing` row found at
   start-up still becomes `Unknown` and is not replayed.
2. **Direct-mount exception**: `SessionOptions.mcp_servers` may mount only servers that expose read-only, local discovery
   or context-query tools; such servers must not call remote services, write files, spawn processes or access scoped
   credentials. Anything that cannot be statically proven read-only is treated as a side-effecting tool.
3. **No reliance on in-bridge approval**: ACP `session/request_permission` is only a protocol signal, not a release
   authority. The MCP proxy is the mandatory interception point for side-effecting tools; when the `PermissionHandler`
   denies, the upstream is not called and no consumable ticket is produced.
4. **Identity**: every call accepted by the proxy carries a scoped token bound to Task/Attempt/Session; the Operation
   Record stores the harness id, session/attempt, tool/server id, normalized argument digest and result status. An
   identity constructed by the harness never replaces an octog-issued token.
5. **Internal `sys_*` tools** use the same boundary: scoped token, `PermissionHandler`, Operation Ledger.
6. **Future changes**: allowing a harness to connect directly to side-effecting MCP servers requires a separate RFC.

## 2.6 Four cross-decision hard constraints

1. **Parent/child cancel, failure and reclamation loop** (D2/D3/D6): a parent cancel propagates to all non-terminal
   descendants; a child failure never auto-cancels siblings; a parent timeout stops descendant workers before
   reclaiming; a worktree is deleted only after the worker is confirmed stopped; restart recovery preserves
   cancel-propagation and reclamation progress.
2. **Immutable reviewer snapshot**: `implementer → create immutable snapshot → reviewer (independent worktree) → bind
   the result to (snapshot_id, commit_sha, diff_digest, reviewer_engine_id, vendor) → verify identity → accept/reject`.
   If new changes land during the review, the old result must not be used for the new version; the orchestrator exposes
   no merge tool.
3. **Plugin trust boundary**:
   - **Trust source**: by default only user-level plugins are discovered and enabled; the workspace-level
     `.octog/plugins/` is disabled by default and enabled only by an explicit CLI argument or an operator allowlist.
     Discovery ≠ trust ≠ execution authorization — otherwise any repository carrying `.octog/plugins/` runs an arbitrary
     launcher as soon as it is cloned.
   - **Start-up environment**: forced `env_clear`; only variables declared in the manifest and allowed by operator policy
     are injected; a manifest declaration does not grant access by itself.
   - **Audit**: record start, exit, exit code and a sanitized stderr digest; the audit log itself must not leak credentials.
   - A plugin must not bypass the orchestrator to create Tasks. Signing and distribution come later.
4. **Approval, isolation and long-context admission** (based on Gate 0):
   - **octog is the only release/merge authority**: in `auto` mode the bridge does not forward
     `session/request_permission` and no valid ticket is produced. `auto` / `yolo` / `bypassPermissions` / `agent` /
     `agent-full-access` are forbidden at start-up; the claude bridge is set explicitly with `set_mode(default)` and
     the codex bridge with `set_mode(read-only | workspace-write)`. Both bridges auto-approve in their default mode, so
     `set_mode` is mandatory; a bridge whose internal auto-approval cannot be disabled is barred from the unattended
     auto-merge path and triggers a start-up warning. The brain additionally loses write tools and the bare shell: per
     RFC 0057 this is enforced as denial at the octog Permission Enforcement Point for brain sessions, verified by a
     real-bridge probe, because ACP has no tool-removal request.
   - **Configuration isolation**: `env_clear` does not cover user-level config files or hooks. The claude bridge must
     set `_meta.claudeCode.options.settingSources: []` and disable hooks; the codex bridge must use an isolated
     `CODEX_HOME` with a minimal config (the permission mode can only be set through ACP `set_mode`, not config). After
     isolation, `base_url` and credentials must be injected explicitly by octog through an allowlist. Anything that
     cannot be isolated is an untrusted environment and must not be silently allowed.
   - **Post-hoc reconciliation (Drift Check)**: before a child session ends or is reclaimed, compare worktree changes
     with the ledger; any unledgered change goes straight to `NeedsHumanCheck` and blocks the flow.
   - **Engine capabilities and admission**: `systemPrompt` `override` (claude) and `append` (codex) are declared
     separately; brain admission must pass an “instruction-following probe + minimal context” test and cannot rely on
     the model name. Admission thresholds use two meters: claude has a hard token limit (measured at roughly 2.3
     characters/token, reserving room for the system prompt and tool schemas); codex also has a 1,048,576-character
     limit per message, and a drop in `used` is recorded as an auto-compaction event; `usage_update.size` is telemetry
     only. Critical orchestration state must live in the ledger and be queryable through `sys_*`.

## 2.7 `examples/polly` acceptance diff whitelist

Files: `examples/polly/config.yaml`, `agents/{claude_code,codex}/config.yaml`,
`skills/{investigate,fanout,cross-review}/SKILL.md`. This octog example supports only `claude_code` and `codex`:
the other five upstream worker directories are removed, and the root prompt and skills are adjusted to the
two-worker roster. The key changes below are also required.

| Key (exact path) | octog handling |
| --- | --- |
| `yolo` / `permission_mode` | Removed; rejected at validation |
| `sandbox` and `os_env.type` at any depth | Removed; rejected at validation (octog cannot honour “no sandbox”) |
| The whole `terminals` block | Removed; rejected at validation in P0 |
| `config_path` under `spawn` | Removed; rejected at validation |
| `type` / `function.path` under `guardrails.policies` | Rewritten to octog named policies `spawn_bounds`, `blast_radius`, `purpose_guard` with the same parameter names (`gate_pushes`, `max_dispatches_per_turn`, `dispatch_tools`, `allowed_purposes`) |
| `executor.type` | Mapped by the adapter alias to the octog runtime (D1) |
| `executor.config.harness` | The adapter maps the external harness name to the octog canonical name (D1) |
| `executor.config.smart_routing_harness` | No octog equivalent; ignored in P0 (D1) |

This whitelist (the acceptance diff whitelist) is independent of the alias compatibility whitelist in D1, which is a proper subset of it and only constrains the adapter's key mapping. The whitelist contains a few non-authorization keys (`sandbox` / `os_env.type`) because octog cannot honour them. Any
difference outside the whitelist fails T1.

## 2.8 Acceptance tests (T1–T8)

- **T1 Acceptance diff whitelist**: `git diff --no-index <upstream>/examples/polly <octog>/examples/polly` touches only the keys in
  §2.7 and the documented two-worker roster adaptation; `octog agents validate examples/polly` passes (3 YAML files +
  3 `SKILL.md`).
- **T2 Start-up and readiness**: `sys_session_get_info.configured_harnesses` returns the 2 agreed worker keys
  (`claude-native`, `codex-native`); installed
  claude-code/codex are `true` only after `set_mode` and configuration isolation succeed (RFC 0057 D-T2a/b) and, for brain
  use, the confinement probe passes (RFC 0057 D-T2c), otherwise they report `false` / `"binary-missing"` /
  `"needs-auth"` / `"version-too-low"` / `"mode-unsupported"` / `"isolation-unsupported"` / `"attestation-failed"`;
  when the brain is not ready, `octog run` fails immediately.
- **T3 Dispatch and inbox**: `sys_session_send` creates a child Task and an independent worktree; the parent turn may end
  once the handle is returned; on completion the parent receives the structured result via `sys_read_inbox`; the
  read-only constraint for `review` / `explore` holds.
- **T4 Concurrent governance and quota**: with two child Tasks under one parent, one entering ASK neither freezes the
  sibling nor revokes its tokens; `spawn_bounds` counted per parent Attempt still holds after a restart (re-entry within
  the same Attempt does not reset, a new Attempt does).
- **T5 Crash recovery**: kill after `Executing` but before the handle is written back; after the restart the child Task's
  Operation is `Unknown`, nothing is replayed automatically, the parent inbox receives a needs-human-check notice, and
  there is no second write.
- **T6 Mechanised review**: no merge tool; the reviewer only receives the diff snapshot path; same vendor triggers a
  warning and requires explicit operator release; a downgrade requires authorization and full audit (recording the
  original review requirement, the actual engine and vendor, the authorizing principal and the reason); review is never
  silently bypassed.
- **T7 Harness plugin**: a mock ACP stdio plugin appears in the readiness table and is dispatched successfully; a bad
  manifest is quarantined without affecting other harnesses; a workspace-level plugin is not loaded unless explicitly
  enabled.
- **T8 Tool surface**: declared external MCP tools and internal `sys_*` tools all pass through the scoped token, the
  permission decision and the Operation Ledger; the full call path harness → octog MCP boundary → upstream server must
  be exercised, checking zero upstream calls on denial, paired `Executing` / terminal ledger rows on release, and no
  replay of `Unknown` after a restart; the direct read-only exception needs a negative test proving fail-closed behaviour
  when a side-effect capability is declared. MCP tools are lazily discovered, so the start-up tool list is not enough.

# 3. Prerequisite

## 3.1 Completed gate (Gate 0, closed 2026-12-22)

Gate 0 ran against the two real bridges outside the repository (`claude-agent-acp@0.117.1`, `codex-acp@2.14.1`, the
same versions as `preset.rs`). The dated measurements below are the basis of this RFC's contract; the POC artifacts are
not delivered with the repository.

- **ACP, both bridges**: initialize handshake, stdio MCP mount, 270-line system prompt verified by canary probes at
  three positions (claude `override` / codex `append`), byte-identical `sys_session_send` arguments at the stub, and
  cross-process `session/load` resume all PASS.
- **Multi-model admission**: 5 claude models + 5 codex models pass; `qwen3.8-27b` (insufficient context) and
  `group/flash[low]` (instruction following below bar) show why the admission probe is required.
- **Approval A/B and configuration isolation**: both bridges auto-approve in their default mode and forward
  `session/request_permission` after an explicit `set_mode`; claude `settingSources: []` and an isolated codex
  `CODEX_HOME` are both verified.
- **D4 race**: the claude bridge lets two processes drive the same session concurrently; the codex bridge rejects it
  (`-32600` / `thread_active_writer`).
- **Real long context**: `claude-haiku-5-5[1m]` passes a single 875,478-token turn and fails explicitly with
  `Prompt is too long` at about 1,051,276 tokens; codex `gpt[medium]` passes a 230,083-token turn, has a
  1,048,576-character limit per message, and auto-compacts over several turns (`used` drops from 488,111 to 270,964).
- **YAML crate**: four candidates × polly's 8 YAML files + semantic fixtures, all building on 1.95.0-msvc;
  `yaml_serde 0.10.7` selected (the POC did not touch the root `Cargo.toml`, `PHASE_SCOPES` or `Cargo.lock`).

## 3.2 Repository engineering items to sync before coding

- **Phase and architecture gate**: the PR that formally introduces `yaml_serde` must update the root `Cargo.toml`
  `phase` (`22 → 23`), the `PHASE_SCOPES` cumulative set in `tools/archcheck`, the allowed phase range, and the
  “unauthorized phase fails / authorized passes” fixtures; the matching spec §15.2 row lands with this RFC.
- **Lockfile**: that PR commits the `Cargo.lock` change.
- **ACP assembly**: `mcpServers[].env` uses the `{name, value}` array form (objects are rejected, `env: []` replaces
  the whole environment); `src/adapters/engines/acp/mod.rs` is changed to use the SDK's
  `NewSessionRequest.system_prompt` / `mcp_servers`. A cold `npx -y` install takes over 4 minutes on the test machine
  and is indistinguishable from a handshake failure, so the critical path must be pre-warmed or pre-installed.
- **The T1 whitelist and `PHASE_SCOPES` are two separate mechanisms** and are updated separately.

## 3.3 Not yet verified — must be defined before the corresponding slice is coded

The following items carry a contract direction here but are **not verified facts**; the implementation PR must first
provide a testable definition that passes review:

- **Process-stop evidence** (§2.4): local PID / start time / process-tree snapshot, termination proof for remote
  workers, and the rule for PID reuse.
- **Purpose partial order** (§2.3 item 5).
- **Transaction mapping of the same-parent causal order** (§2.2): concrete transaction boundaries and read order for
  dispatch, child Task creation, completion notification and inbox consumption.
- **Plugin naming** (§2.6 item 3): user-level and workspace-level directory constants, the enabling config key, the CLI
  argument name, audit fields and negative tests. This RFC uses `.octog/plugins/` as the workspace-level path; the
  remaining names are fixed before P23-B is implemented.
- **MCP proxy three-path measurement** (§2.5, T8): deny / release / restart.
- **A parent wait timeout coinciding with a child Task in `NeedsHumanCheck`**: state transition, notification merging
  and the human-check path.

## 3.4 Delivery slice order

1. **P23-A (execution-chain prerequisite)**: ledger-bound `ToolExecutor`, named-policy `PermissionHandler` replacing
   `DenyAllTools`, the MCP tool execution path, the internal Application/Orchestrator execution entry and Chat/Task
   Lane assembly. Without it none of the later semantics is observable.
2. **P23-B (F1 + M + F3)**: formal introduction of `yaml_serde`, `AgentSpec` / `AgentRegistry`, harness aliases and the
   plugin (manifest + launcher), `SkillCatalog`, `SessionOptions` extension, `octog agents validate`.
3. **P23-C (F2 + G)**: child Task lineage migration, D2 `WaitingChildren` and the D8 inbox read model, D3/D4/D5 fencing
   and quota, the `sys_*` backend, operator standing authorization and approval timeout, worktree / snapshot /
   Drift Check.
4. **P23-D (acceptance and roster)**: the `octog run` CLI shell, running `examples/polly` end to end (2 harnesses),
   conditional integration of the remaining harnesses, `sys_list_models` / `sys_advise_models`.

Under the ordering rule of spec §16, P23-A starts after Phase 22 acceptance (already satisfied); each slice's
acceptance evidence is recorded in the closing comment of its Issue.

# Spec revision

This RFC PR also changes `docs/PROJECT_SPEC.md`:

- §1: the phase range extends to Phase 0–23; the core-capability list gains declarative multi-agent orchestration.
- §2: Phase 23 adds an orchestration chain beside the existing controlled chains.
- §8.1 / §8.2: add `WaitingChildren` and its legal edges.
- §8.4: named follow-up of a child Task may resume a session across Attempts (D4); every other Task keeps “a Session is
  not reused across Attempts”.
- §15.2: add the Phase 23 dependency row (`yaml_serde`).
- §16 / §17: add the Phase 23 delivery goals and test matrix.

# Drawbacks

- A new Task state, lineage columns and a migration make the state machine and recovery paths more complex; every new
  edge needs failure-injection tests.
- Mechanising rules that lived in prompts means more non-configurable hard constraints, and upstream agent directories
  must be changed on the whitelisted keys before they run.
- A new YAML dependency and parsing surface widen the supply chain and the input-validation surface.
- Both bridges auto-approve by default, so octog must maintain explicit `set_mode` and configuration isolation per
  bridge, and a bridge upgrade may change behaviour.

# Rationale and alternatives

| Alternative | Why not |
| --- | --- |
| Upstream Python module paths as compatibility policy IDs | A Rust project does not carry upstream Python identifiers in source; policies always use octog names |
| A new `EngineKind` variant for non-ACP harnesses | Violates “ACP/MCP only through official SDKs, no hand-written protocols”; change polly instead |
| Multiple holders inside one Task for fan-out | Task state is single-valued: one child's ASK sends the whole batch to `WaitingApproval`, and a restart sends the whole batch to `NeedsHumanCheck`; it also changes the scope of approval/locks/tickets/tokens/ledger/reconciliation |
| Governing `yolo` / `auto` instead of rejecting it | Upstream it literally means `--dangerously-bypass-approvals-and-sandbox`; unattended runs rely on operator standing authorization |
| Inbox option A (scheduler consumes the outbox and re-enqueues) | Re-enqueues per notification and conflicts with D2's coalesced wake-up |
| A hand-written YAML subset parser | polly uses block scalars, lists and nested maps |
| `serde_yaml` | Deprecated (crates.io `0.9.34+deprecated`) |
| `noyalib` / `serde-saphyr` | Duplicate keys last-wins and unknown tags silently dropped; not fail-closed |
| In-process dynamic loading for harness plugins | Rust has no stable ABI and this repository forbids `unsafe` |
| An external host driving the octog API | Transactions, enforcement points and the brain's engine turns must be visible to the kernel; guardrails, the ledger and recovery are octog's added value |

# Prior art

- Upstream [`omnigent/examples/polly`](https://github.com/omnigent-ai/omnigent/tree/main/examples/polly): the acceptance
  target of this RFC and the source of the `sys_*` tool semantics; its orchestration rules live in prompts/skills, and
  this RFC mechanises the decidable parts.
- This repository's Phase 20 Notice Outbox / Inbox (RFC 0246): D8 adds an addressed read model on top instead of new
  storage.
- This repository's Evolution L1 `SkillFilePort` (RFC 0268): the write side; F3 is a separate read-side path.

# Unresolved questions

The items in §3.3 must be defined before the corresponding slice is coded; the plugin directory and config key names
may be settled during this RFC's review.

The following are intentionally out of scope and need a separate RFC before implementation:

- Letting a harness connect directly to side-effecting MCP servers (§2.5 item 6).
- Observability evolution such as session event persistence, token usage accounting and explicit termination reasons
  (it runs in parallel with, and does not block, [octog/octog#1](https://github.com/octog/octog/issues/1)).
- Plugin signing and distribution.

# Future possibilities

- Exposing the same Application/Orchestrator interface over HTTP as `octog run`.
- Integrating additional harnesses through harness plugins when there is a concrete need and an upstream ACP bridge exists.
- A mapping for `sys_terminal_launch` and the `terminals` declaration.

# Amendments

## 2026-12-25

- Narrowed the built-in worker roster and the `examples/polly` fixture to `claude_code` and `codex`. The five
  conditional aliases and worker directories were removed.

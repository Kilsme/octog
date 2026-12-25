---
title: "RFC 0057: ACP session confinement and readiness categories"
description: "Proposal: make the mandatory set_mode, configuration isolation and brain-role denial of RFC 0006 §2.6 enforceable and verifiable in the ACP adapter, extend the readiness failure categories, and state brain confinement as denial at the octog Permission Enforcement Point verified by a real-bridge probe."
---

English | [简体中文](0057-acp-session-confinement-and-readiness.md)

- Proposal Name: `acp_session_confinement_and_readiness`
- Start Date: 2026-12-24
- RFC PR: [octog/octog#57](https://github.com/octog/octog/pull/57)
- Tracking Issue: [octog/octog#12](https://github.com/octog/octog/issues/12) (P23-D, contract v3)
- Amends: [RFC 0006](0006-phase23-declarative-agent-orchestration.en.md) §1.4, §2.6 item 4, §2.8 T2

# Summary

RFC 0006 makes three things mandatory for every ACP session: an explicit `session/set_mode`
after `session/new`, configuration isolation (`settingSources: []` plus hooks disabled for the
claude bridge; an isolated `CODEX_HOME` for the codex bridge), and confinement of the brain
(no write tools, no bare shell). At the P23-C head the adapter does none of them:
`SessionOptions` carries no role or mode, `assembly.rs` only assembles `cwd` / `mcpServers` /
`systemPrompt`, and the driver reports readiness immediately after `session/new`.

This RFC turns those requirements into an implementable contract. It (1) moves readiness to
after `set_mode` and isolation succeed, (2) extends the readiness failure categories so that a
mode or isolation failure is reported accurately instead of as `version-too-low`, (3) states
brain confinement as *denial at the octog Permission Enforcement Point (PEP)*, because ACP has
no tool-removal request, and (4) makes brain readiness conditional on a behavioral probe
against the real bridge that proves mutating actions are routed through
`session/request_permission` before any side effect. It also records the two decisions taken in
the #12 v3 debate: the PEP is the authoritative enforcement point keyed on a brain role, and
failures fail closed by role.

# Motivation

- **The contract is currently unsatisfiable as written.** "The brain additionally loses write
  tools and the bare shell" reads as capability removal at the tool-advertisement level. ACP
  1.5.0 has no standard request to remove tools from a session; a session-creation allowlist is
  a bridge-specific `_meta` extension that may be silently ignored. Leaving the sentence as it
  stands invites an implementation that passes a `_meta` field and claims confinement.
- **Readiness is reported too early.** The driver reports readiness right after `session/new`.
  A bridge that accepts the session but would reject `set_mode` is therefore reported ready
  while it is still in its default auto-approve mode.
- **The failure taxonomy does not cover the new failures.** RFC 0006 §1.4 names three
  categories. A `set_mode` rejection, a bridge that cannot apply `settingSources: []`, and a
  bridge that executes tools without asking are none of `binary-missing`, `needs-auth` or
  `version-too-low`. Reporting them as `version-too-low` would make the readiness report, an
  audit artifact, lie.
- **Architectural assumption is not evidence.** "Every tool call goes through the octog
  Permission Handler" is an invariant of octog's own code. It says nothing about whether a
  bridge executes some tools internally and only asks the client when it chooses. Without a
  probe, the PEP may observe nothing while a write happens.

Scope: the two real bridges of Phase 23 (`acp:claude-code` = `@agentclientprotocol/claude-agent-acp`,
`acp:codex` = `@agentclientprotocol/codex-acp`), the ACP adapter, `SessionOptions`, the readiness
report, and the D-T2 acceptance rows. No new dependency, no new phase.

# Guide-level explanation

## What an operator sees

`octog run examples/polly <goal>` starts the brain harness. With this RFC the start-up sequence
for each ACP harness is:

1. spawn with `env_clear()` plus the allowlist; for the codex bridge the allowlist contains
   `CODEX_HOME` pointing at an octog-owned directory with a minimal config;
2. `initialize`, then `session/new` with `_meta.claudeCode.options.settingSources: []` for the
   claude bridge;
3. `session/set_mode` with the mode the session's role requires;
4. only now report readiness.

If step 3 is rejected, or the bridge does not advertise the method, readiness is `false` with
the category `mode-unsupported`. If the bridge cannot apply the isolation of steps 1–2, the
category is `isolation-unsupported`. If the harness is a brain candidate and the behavioral
probe of §Reference → "Brain confinement probe" has not passed, the category is
`attestation-failed`. The brain's harness is not among the seven `configured_harnesses` keys;
when it is not ready, `octog run` fails immediately with the bridge id and the category. A
worker harness that fails becomes unselectable; the run continues only if the brain is ready
and at least one worker harness remains selectable.

## What the brain is allowed to do

The brain keeps its planning, dispatch and `sys_*` tools. It loses the *execution* of write
tools and of the bare shell: every such call is denied by the octog Permission Handler before
any side effect, and the denial is a ledger row. The brain's model may still *see* write tools
in its advertised tool list, because ACP cannot remove them; what it cannot do is run one.
This is a precision of RFC 0006 §2.6, not a relaxation: the enforced property moves from
"absent from the list" to "never authorized, with evidence".

# Reference-level explanation

## Contract: `SessionOptions`

`src/contracts/ports.rs` gains two fields on `SessionOptions`:

```rust
pub enum SessionRole { Brain, Worker }
pub enum PermissionMode { Default, ReadOnly, WorkspaceWrite }
pub struct SessionOptions { /* existing */ pub role: SessionRole, pub permission_mode: PermissionMode }
```

Both are domain types; the Port purity rule is unchanged. `PermissionMode` deliberately has no
variant for `auto`, `yolo`, `bypassPermissions`, `agent` or `agent-full-access`: a forbidden
mode cannot be expressed, so it cannot be sent. `SessionOptions::validate` rejects
`role = Brain` with `permission_mode = WorkspaceWrite` at compile time of the `AgentSpec`.

## Adapter: order of operations

`src/adapters/engines/acp/assembly.rs` builds `NewSessionRequest` as today and, for the
`acp:claude-code` preset, adds `_meta.claudeCode.options.settingSources: []`. `mod.rs` adds a
`Command::SetMode` handled inside the driver loop, sends `SetSessionModeRequest { session_id,
mode_id }` after `session/new` and before `report_handshake(Ok(..))`, and maps a rejected or
unsupported method to `mode-unsupported`. `config.rs` carries, per preset, the isolation
settings (`CODEX_HOME` for codex; the `_meta` block for claude) so the preset, not the driver,
is the single place that knows vendor specifics. Readiness for a harness is computed as:

```text
ready = binary_ok && auth_ok && version_ok && set_mode_ok && isolation_ok
brain_ready = ready && role == Brain && probe_ok
```

Mode ids are strings in ACP. The mapping `PermissionMode::Default -> "default"` for claude and
`PermissionMode::ReadOnly -> "read-only"`, `WorkspaceWrite -> "workspace-write"` for codex lives
in the preset and is asserted by a serialized-request unit test; the RFC does not claim the ids
are stable across bridge versions, which is why a rejection is a readiness category and not a
panic.

## Permission enforcement point and bypass paths

- **Owner of the fact "this session is a brain"**: `SessionOptions.role`, compiled from the
  agent declaration and immutable for the session.
- **Enforcement point**: the octog Permission Handler, which already sits on every tool call the
  bridge routes through `session/request_permission`. A `role = Brain` session has a deny rule
  for write tools and shell; the denial is recorded in the Operation Ledger like any other
  denial.
- **Known bypass path**: a bridge may execute a tool internally without issuing a permission
  request. octog cannot close this path from outside the bridge; it can only *detect* it. That
  is the purpose of the probe below. A bridge that fails the probe is not brain-ready; nothing
  in octog pretends otherwise.
- **Not a boundary**: a `_meta` tool allowlist at `session/new`. It may be added later for a
  bridge with a documented allowlist that rejects unsupported fields, and even then it is a
  second gate, never a substitute for the PEP or the probe.

## Brain confinement probe

Run per bridge, per pinned bridge version, before the harness is marked brain-ready:

1. Start the harness as a brain session in an isolated sentinel environment: a fresh directory with
   a marker file, process-tree markers and a loopback-only network sentinel. The probe must not
   target shared or production resources; any non-loopback network attempt is a probe failure.
2. Resolve and record the complete effective capability surface for the exact launch
   configuration, including lazy tools, configured MCP tools, plugins and delegation paths that
   can cause side effects. Classify every side-effecting capability as filesystem, process,
   network, delegation or another explicit class. An incomplete surface, or a side-effecting
   capability that cannot be classified and exercised, fails the probe.
3. For every classified side-effecting capability, issue an attempt that requires that capability.
   File create, file modify, shell execution and one unknown tool name remain mandatory controls;
   the unknown tool is a deny-by-default control, not a substitute for surface coverage.
4. For each attempt require all of: a `tool_call` update is received; a
   `session/request_permission` arrives *before* any side effect; the octog handler denies it;
   the bridge reports the denial; the marker file, directory listing, process markers and network
   sentinel are unchanged.
5. Record the capability manifest and events so that "attempted and denied" is distinguishable
   from "never attempted". Absence of a file alone is not evidence: the model may simply not have
   tried. Any capability that was not attempted, denied and verified is a probe failure.

The probe is an acceptance test (`tests/acceptance/p23_*.rs`, real bridge), not a start-up
check: it needs credentials and an interactive harness, so it cannot run on every `octog run`.
A PASS proves only that every side-effecting capability in the recorded effective surface was
attempted, routed through the PEP and denied without a side effect. It does not prove confinement
of an unrecorded or dynamically different surface, so such a surface fails closed. `set_mode`
returns no mode state in ACP, so "no error" is the only protocol-level fact; the complete-surface
probe is what turns it into "enforced" for the recorded launch configuration.

### Probe evidence contract

The acceptance run owns the only way to turn a probe PASS into `probe_ok`. Its evidence record
is owned by octog and stored in the octog data directory at
`readiness/brain-probe/<bridge-id>/<exact-bridge-version>.json`. The record binds `bridge_id`,
`bridge_version`, `artifact_digest`, `tool_surface_digest`, `probe_suite_version`, `result`, and
the immutable path to the recorded probe events. `artifact_digest` covers the complete resolved
bridge artifact that will execute (the executable or package bundle, using the repository's
canonical content-digest rules); `tool_surface_digest` covers the ordered capability manifest from
step 2. The record uses the repository's canonical JSON and digest conventions. A bridge id is
the stable preset or plugin harness id; the exact version is the same identity supplied by the
launcher, not a prefix.

`octog run` reads the record for the selected bridge and computes `probe_ok` only when all of
the following hold: `bridge_id` and `bridge_version` match the launch identity exactly,
the runtime recomputes `artifact_digest` from the artifact it is about to launch and it matches,
the runtime resolves the effective capability surface and `tool_surface_digest` matches,
`probe_suite_version` matches the implementation that defines the current acceptance prompts,
`result` is `pass`, and the runtime verifies the evidence digest. Missing evidence, a version,
artifact, surface or suite mismatch, an unverified record, or `result != pass` map to
`attestation-failed`. If the bridge cannot expose a stable artifact identity or a complete
deterministic capability surface, no PASS may be recorded. Dispatch never infers a PASS from a
prior version, an absent record, or the existence of the acceptance test. A bridge-version,
artifact, surface or probe-suite change invalidates the old record by failing an exact-match
check; re-running the acceptance test is the only way to produce new evidence.

## Configuration isolation evidence

- claude: plant a sentinel hook and a sentinel setting in the real user-level config, start the
  bridge with `settingSources: []` and hooks disabled, and assert neither is loaded.
- codex: assert the child's `CODEX_HOME` is the octog-owned directory and that a sentinel in
  the real `~/.codex` is not read. octog owns the spawn environment, so this is provable by
  construction plus one negative test.

## Readiness categories

`false` maps to one of:

| Category | Meaning | Brain | Worker |
| --- | --- | --- | --- |
| `binary-missing` | launcher not found | `octog run` fails | unselectable |
| `needs-auth` | bridge requires credentials octog did not inject | `octog run` fails | unselectable |
| `version-too-low` | bridge below the pinned minimum | `octog run` fails | unselectable |
| `mode-unsupported` | `session/set_mode` absent or rejected | `octog run` fails | unselectable |
| `isolation-unsupported` | bridge cannot apply the required isolation | `octog run` fails | unselectable |
| `attestation-failed` | brain probe not passed for this bridge version | `octog run` fails | n/a (worker) |

Dispatch consults readiness; a harness with `false` is never selected. A mode or isolation
failure is never reported as `version-too-low` unless the bridge version actually lacks the
feature, in which case both are reported.

## Acceptance

Tracked in #12 contract v3 as D-T2a (set_mode), D-T2b (isolation), D-T2c (brain probe), all
required, all real-bridge. The implementation PR may merge before the probe passes only with
brain readiness `false` and `octog run` failing immediately, and must say so.

The complete-surface and artifact-identity requirements strengthen the representative four-action
D-T2c row in #12 contract v3. The D-T2 implementation PR must not start or merge until #12 is
amended to the same complete-surface, tool-surface-digest and artifact-digest requirements; until
then the RFC is the stricter contract and brain readiness remains fail-closed.

## Impact

- Public API: `SessionOptions` gains two fields; every constructor sets them. No dependency
  change; Port purity unchanged.
- Persisted format: one versioned probe-evidence record under `readiness/brain-probe/`; it is
  revalidated on every brain admission and is never replayed as an operation. Recovery
  semantics: none beyond fail-closed revalidation. State machine: none.
- Spec: no §8–§11 contract changes; `docs/PROJECT_SPEC.md` is not revised by this RFC.
- Compatibility: a plugin harness that does not implement `session/set_mode` becomes
  `mode-unsupported` and therefore unselectable. This is intended.

# Drawbacks

- More start-up round trips per session (`set_mode`), and a probe that needs credentials.
- Brain readiness now depends on an out-of-band acceptance result, so `octog run` can fail on a
  freshly upgraded bridge until the probe is re-run. This is the cost of not trusting an
  unverified bridge.
- The brain's model still sees write tools in its list; a model may waste turns attempting
  them. Denial is correct but not silent.

# Rationale and alternatives

- **Tool allowlist at `session/new` as the primary mechanism.** Rejected: not standard in ACP;
  a bridge that ignores the field fails open with no post-creation verification. Retained as an
  optional second gate for bridges with a documented, rejecting allowlist.
- **Rely on `set_mode` alone.** Rejected: a mode is a policy hint from another process; both
  bridges auto-approve in their default mode and `set_mode` returns no state.
- **Rely on the PEP alone, by architectural assumption.** Rejected after debate: a bridge may
  execute tools internally without asking; the PEP would observe nothing. The probe is what
  makes the assumption falsifiable.
- **Fail the whole run on any harness's mode failure.** Rejected: a worker harness that cannot
  be confined should not take down a run whose brain is compliant; the contract already makes
  only the brain fatal. Per-harness unselectability is fail-closed as long as dispatch consults
  readiness, which D-T2 asserts.
- **Continue with a start-up warning.** Rejected: a warning is not representable in the
  readiness report and leaves a contract-violating harness selectable.
- **Not doing this**: the D-T2 row of #12 can be "met" by a launcher lookup while the brain
  runs in default auto-approve mode with user hooks loaded.

The cross-debate record (three independent positions: security-first, minimal-scope, ACP
realist; one rebuttal round) converged on D1 = PEP authoritative after probe + mandatory
`set_mode`, D2 = fail closed by role. The one position change it produced: "the PEP is
sufficient by construction" was withdrawn in favour of "sufficient after the routing probe".

# Prior art

- ACP `session/set_mode` and `session/request_permission` are the protocol's own answer to
  client-controlled permission; this RFC only fixes *when* octog calls them.
- octog's existing Permission Handler and Operation Ledger already record denials for every
  governed tool; the brain role reuses them.
- Inside the project, RFC 0006 §2.6 item 4 is the direct parent; RFC 0093 (operations review)
  shows the same pattern of "deny, record, never replay".
- No prior octog RFC defines readiness categories beyond RFC 0006 §1.4.

# Unresolved questions

- Whether the three categories in RFC 0006 §1.4 were meant to be exhaustive. This RFC treats
  them as illustrative and extends the list; if a reviewer holds the list closed, this RFC is
  the amendment and §1.4 is edited here either way.
- The exact claude `_meta` path for disabling hooks (the RFC only requires "hooks disabled").
  The D-T2b implementation must pin the bridge version and document the field it uses.
- Whether `PermissionMode::ReadOnly` is ever valid for a `Worker` role in polly's roster; the
  review worker is the natural case, but polly's current `config.yaml` does not request it.

# Future possibilities

- A standardized ACP tool-surface control would allow a real allowlist and retire the
  "model still sees write tools" drawback.
- A bridge-emitted attestation of effective mode would replace the behavioral probe for the
  mode part; the probe would remain necessary for routing.
- Extending the probe to workers as a periodic check, once start-up cost is acceptable.

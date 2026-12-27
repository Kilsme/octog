---
title: "RFC 0012: Dual-engine adapters (EngineCatalog, EngineSelector, AcpEngine, ModelProviderEngine)"
description: "RFC for the dual-engine adapters: engine registration and routing/binding semantics, ACP SDK selection and process isolation, tool-name normalization, and model-provider capability downgrade."
---

English | [简体中文](0012-dual-engine.md)

- Proposal Name: `dual_engine_adapters`
- Start Date: 2026-12-14
- RFC PR: [octog/octog#12](https://github.com/octog/octog/pull/12)

# Summary

This proposal defines how Phase 1 ("dual engine") lands: `EngineCatalog` registers and looks up
engines by id, `EngineSelector` picks an engine **when a Session is created** and pins that binding,
`AcpEngine` drives external Agent CLIs (Claude Code and Codex first) through the official
`agent-client-protocol` SDK, and `ModelProviderEngine` talks to OpenAI-compatible APIs directly and
runs a tool-calling loop.

Spec §2.2, §5, §15 and §16 already fix the responsibilities and the safety requirements. This RFC only
fills in what the spec does **not** define: engine id naming, registry structure, how the binding and
fallback rules are enforced, the ACP child-process start/stop sequence (including what to do because the
SDK has no `env_clear()`), the keys and conflict rules for `call_mcp_tool` normalization, the
`reasoning_effort` capability table, and the two extension points added for this work
(the `ToolExecutor` Port and `DomainEvent::EngineFallback`).

# Motivation

Phase 0 delivered the contracts, the Task state machine, the EffortRouter and the architecture gate, but
no engine at all: `ExecutionEnginePort` is a trait without an implementation and
`bootstrap/composition_root.rs` is still empty. Phase 1 has to make sessions actually run, and
`docs/rfcs/README.md` requires an RFC for "new or replaced technology choices (storage driver, Engine
SDK, IPC mechanism)" and for "public interfaces, Ports or extension points the spec does not define yet".

Three questions must be settled before code, otherwise Phase 1 gets reworked:

1. **How the binding rule is enforced.** The spec says a created Session may not silently switch engines.
   That is a safety property, and it must not depend on reviewers remembering it. The design should make
   switching unrepresentable in the type system rather than guarded by a runtime `if`.
2. **How the ACP child process is isolated.** Spec §5 requires `env_clear()` plus an explicit allowlist
   plus an isolated HOME/profile. But the official SDK's process wrapper (`AcpAgent`) only **appends**
   environment variables; it offers neither clearing nor `current_dir`. Copying its example leaks API
   keys, proxy variables and the host profile into the agent process, which bypasses §5 items 2-4.
3. **How provider capabilities degrade.** `reasoning_effort` is not a universal OpenAI-compatible field;
   sending it blindly is either rejected with 400 or silently ignored. Spec §2.3 requires that
   "unsupported model parameters must not be passed blindly", which needs a checkable capability table.

Expected outcome: at the end of Phase 1 one set of Ports drives both ACP sessions and model sessions, and
the difference between them is confined to capability negotiation and event mapping, never to safety
properties.

# Guide-level explanation

## New concepts

**Engine id**: ACP ids use `<kind>:<name>`, while LLM ids use `<kind>:<dialect>:<name>`. Phase 1 ships
`acp:claude-code` and `acp:codex`; configured model providers register under their names (for example,
`llm:openai:chat` and `llm:openai-compatible:task`). The implementation provides the id
(`ExecutionEnginePort::id()` returns `&str`), and configuration may only reference registered ids.

**Binding**: the result of creating one Session, including the engine id actually used. A binding never
changes, and a Session exposes no method that could move it to another engine.

**fallback**: the substitute path used when an engine is unavailable. It is off by default, only happens
**while creating a Session**, and never applies to an established Session.

## What users see

Target configuration shape (TOML lands with the config-file phase, see "Unresolved questions"):

```toml
[engine.routing]
chat = "llm:openai:chat"
task = "acp:claude-code"

[engine.fallback]
enabled = false
chat = ""
task = ""

[engine.acp.claude-code]
command = "npx"
args = ["-y", "@zed-industries/claude-code-acp"]
env = { ANTHROPIC_API_KEY = "ANTHROPIC_API_KEY" }   # the value is a host env var NAME, not the secret

[engine.acp.codex]
command = "npx"
args = ["-y", "@agentclientprotocol/codex-acp"]

[engine.llm.openai]
base_url = "https://api.openai.com/v1"
model = "gpt-5"
api_key_env = "OPENAI_API_KEY"
```

Phase 1 does not parse configuration files yet, so the same fields are built from environment variables
(`OCTOG_ENGINE_CHAT`, `OCTOG_ENGINE_TASK`, `OCTOG_ENGINE_FALLBACK`) with the defaults shown above.

Three failure messages (wording is English because it goes into `AgentError`):

- Routing to an unregistered id: `engine acp:claude-code is not registered`; it fails and does not fall
  back while fallback is disabled.
- The ACP child exits immediately:
  `engine acp:codex failed to start: agent exited during the handshake (exit status: 1); agent stderr: [withheld: 256 bytes] (agent output can carry credentials)`.
  The text of the standard error is never kept or returned, because it comes from an untrusted process and
  can carry credentials. The error reports the exit status and the size of the standard error only; full
  stdout or prompt content is never put into the error either.
- The model does not support an effort tier: `set_effort` returns `Ok(())`, the session continues, and a
  `debug` log records the ignored `engine/session/tier`.

## Difference from Phase 0

Phase 0's `octog` binary only printed skeleton information. Phase 1 additionally assembles the registry
and the router at startup and logs the health-check result, but still offers no interactive entry point
(Interactive Track arrives in Phase 3). CLI behaviour other than that is unchanged.

# Reference-level explanation

## 1. Files and layering

```
src/
  contracts/
    ports.rs          # + ToolExecutor (new in this RFC)
    events.rs         # + DomainEvent::EngineFallback (new in this RFC)
    errors.rs         # + EngineError::DuplicateId / AgentError::ToolLoopExceeded
    models.rs         # + EngineKind, EngineBinding
  kernel/
    tool_name.rs      # pure rules for call_mcp_tool -> mcp__<server>__<tool>
  adapters/
    engines/
      mod.rs
      registry.rs     # EngineCatalog
      engine_selector.rs # EngineSelector
      acp/{mod.rs, config.rs, transport.rs, session.rs}
      llm/{mod.rs, config.rs, client.rs, session.rs}
  bootstrap/
    composition_root.rs # the only assembly point
```

Dependency direction is unchanged: `adapters/` depends on `contracts/`, `kernel/`, `domain/`; `kernel/`
holds pure rules and does no IO; only `bootstrap/composition_root.rs` references `adapters/`; `main.rs`
references only `contracts/` and `bootstrap/`. `octog-archcheck` checks 1-4 already cover this, so no gate
rule changes are needed.

## 2. EngineCatalog

```rust
pub struct EngineCatalog { /* BTreeMap<&'static str, Arc<dyn ExecutionEnginePort>> */ }

impl EngineCatalog {
    pub fn new() -> Self;
    pub fn register(&mut self, engine: Arc<dyn ExecutionEnginePort>) -> Result<(), EngineError>;
    pub fn get(&self, id: &str) -> Result<Arc<dyn ExecutionEnginePort>, EngineError>;
    pub fn ids(&self) -> Vec<&'static str>;
}
```

- **Registering a duplicate id is an error** (`EngineError::DuplicateId`), not "last one wins": a silent
  overwrite lets two adapters fight over one id while the user's configuration still looks valid.
- A failed lookup returns `EngineError::NotFound` carrying the full id.
- The registry is built and injected by the composition root only; nothing inside `adapters/` may create
  its own registry.
- The registry itself does not run health checks; those happen in `EngineSelector::create_session`.

## 3. EngineSelector and "no silent switching"

```rust
pub struct EngineSelector { registry: Arc<EngineCatalog>, routing: Routing, fallback: FallbackPolicy,
                          events: Option<mpsc::Sender<DomainEvent>> }

pub struct Routing { pub chat: String, pub task: String }
pub struct FallbackPolicy { pub enabled: bool, pub chat: String, pub task: String }
```

Decision table when creating a Session (`track` selects the preferred id):

| Step | Condition | Result |
| --- | --- | --- |
| 1 | `routing[track]` is not registered | fallback off → `EngineError::NotFound`; on → step 3 |
| 2 | preferred engine `health_check()` fails | fallback off → `EngineError::Unhealthy`; on → step 3 |
| 3 | `fallback[track]` is unregistered or unhealthy | return the **preferred** engine's original error (do not hide the root cause) |
| 4 | fallback engine is used | return the binding + emit one `DomainEvent::EngineFallback` + `tracing::warn!` |

**Not wrapping the Session is the point of this design.** `EngineSelector::create_session` returns the
engine's own `Box<dyn AgentSession>`; it does not return a "RouterSession" wrapper that also holds the
registry. That makes "switch engine mid-session" unrepresentable in the type system: no object exists
that both owns a registry and could call `create_session` again. If session migration is ever needed it
needs its own RFC; Phase 1 deliberately leaves no back door.

The binding is returned to the caller as `EngineBinding { engine_id: String, requested: String,
fallback: Option<FallbackInfo> }`, and the caller (ChatSessionPool / BackgroundTrack in Phase 3) records it in
session metadata. Phase 1 has no event bus, so `events` is optional; tests inject a channel and assert the
fallback event, and Phase 3 swaps in the real DomainEvent bus without changing the interface.

`DomainEvent::EngineFallback` is an **additive** contract change:

```rust
DomainEvent::EngineFallback { session_id: SessionId, track: Track, requested: String, used: String, reason: String }
```

No `Value`, no credentials, no prompt, so §4.1 holds. Phase 4's `task_events` must reserve room for it.

## 4. AcpEngine

### 4.1 SDK selection and verification record

| Item | Value | How verified |
| --- | --- | --- |
| crate | `agent-client-protocol` | crates.io API |
| version | `5.9.0` (released 2026-12-11; 5.8.0 / 5.7.0 earlier the same month) | crates.io API |
| license | Apache-2.0 | crate metadata |
| MSRV | `1.88.0` | crate metadata (this project pins 1.95.0, compatible) |
| edition | 2024 | crate metadata |
| features | **all off by default**; this project needs none of them: `process` is unused (reason in 4.2), `stdio` is unused (we own the pipes), `schemars` is unused | crate `Cargo.toml` and `src/lib.rs` docs |
| dependency shape | pins `agent-client-protocol-schema =1.25.0`; no `unstable_*` feature is used | crate sources |

The protocol version is **stable v1** (`Client.v1()`); `unstable_protocol_v2` is not used because v2 sits
behind an unstable feature and may change incompatibly in a minor release under semver.

### 4.2 Why the SDK's `AcpAgent` (`process` feature) is not used

The actual behaviour of `AcpAgent::spawn_process` (`src/acp_agent.rs`):

```rust
let mut std_cmd = std::process::Command::new(&self.config.command);
std_cmd.args(&self.config.args);
std_cmd.envs(&self.config.env);      // append only; there is no env_clear()
```

`AcpAgentConfig` has exactly `command` / `args` / `env`: no `env_clear`, no `current_dir`. Using it means
the child inherits the entire host environment (every provider API key, proxies, `SSH_AUTH_SOCK`, ...) and
HOME cannot be redirected to an isolated directory — which violates §5 items 2, 3 and 4. The SDK itself
documents `ByteStreams` as "the standard way" to plug in a custom transport, and its own doc example is
`tokio_util::compat` plus `tokio::io::std*`.

Therefore: **spawn the child ourselves and hand the pipes to `ByteStreams`**.

```rust
// Sketch; error handling omitted
let mut cmd = tokio::process::Command::new(&cfg.command);
cmd.args(&cfg.args)
   .env_clear()                                  // spec §5 item 2
   .envs(whitelist)                              // item 3
   .current_dir(&cfg.workdir)
   .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
#[cfg(unix)]
{ use std::os::unix::process::CommandExt as _; cmd.as_std_mut().process_group(0); }

let transport = ByteStreams::new(stdin.compat_write(), stdout.compat());
Client.v1().name("octog")
    .on_receive_notification(...)
    .on_receive_request(...)
    .connect_with(transport, move |cx: ConnectionTo<Agent>| async move { /* handshake, sessions ... */ })
    .await
```

`process_group(0)` makes the child the leader of its own process group so that teardown can signal the
whole tree (`npx → node` wrappers orphan the real agent if only the direct child is killed). Windows has
no process groups here; the direct child is killed, as the SDK does.

### 4.3 Environment allowlist

After clearing, **only** the following are injected, and only when the host actually has them (no empty
strings):

| Variable | Source | Purpose |
| --- | --- | --- |
| `PATH` | host | lets `npx` / `claude-code-acp` be found |
| `HOME` | isolated directory (below) | profile isolation, overrides the host `HOME` |
| `TMPDIR` | `tmp/` under the isolated directory | keeps temp files away from the host |
| `LANG` / `LC_ALL` | host (only if present) | keeps output UTF-8 |
| keys listed in configured `env` | value of the same-named host variable | explicitly released credentials, e.g. `ANTHROPIC_API_KEY` |

Isolated directory: `${data_dir}/agents/<engine-name>/home` (mode `0700`), with `XDG_CONFIG_HOME`,
`XDG_CACHE_HOME`, `XDG_DATA_HOME` pointed at subdirectories of it so CLIs do not write state back into
the host profile.

Consequence (must be documented, otherwise it looks like a bug): by default the isolated profile contains
**no** agent login, so `claude-code-acp` / `codex-acp` will ask to log in inside it on first run. Users
either release a credential variable through configuration or point `profile_dir` at a directory they
pre-authenticated. There is no "inherit the host HOME" switch, because that would disable isolation.

### 4.4 Handshake, immediate exit and stderr

1. Right after spawn, hand stderr to a dedicated reader task that counts the bytes it reads and drops
   them. No text is kept, so there is no size cap and no truncation marker: an agent that floods stderr
   costs no memory beyond the counter.
2. Handshake = `initialize` (`InitializeRequest` with no `clientCapabilities` declared) + `session/new`,
   all inside `HANDSHAKE_TIMEOUT` (10 s by default, configurable).
3. During the handshake, `select!` also waits for the child's `wait()`: if the process exits first, fail
   immediately with the exit status and the size of the standard error; if the timeout wins, log that
   size and run the teardown in 4.5 and return
   `AgentError::Timeout`.
4. A process that exits after stdin closed (stdout EOF) is treated the same way, with the size of the
   standard error.

Errors map to `AgentError::EngineUnavailable { reason }` (exit status plus the size of the standard
error, never its text) or `AgentError::Protocol` (protocol-level errors). This makes "immediate exit" and
"withholding of the standard error" testable instead of something you infer from logs.

### 4.5 Teardown (two stages, whole tree)

`close()` / `cancel()` both go through:

1. close the child's stdin (EOF) so well-behaved agents exit on their own;
2. wait `SHUTDOWN_GRACE` (2 s by default);
3. still running → `SIGTERM` the process group;
4. wait another 2 s;
5. still running → `SIGKILL` the process group;
6. `wait()` to reap, stop the stderr reader, drop the transport.

`prompt()` after close returns `AgentError::SessionClosed`. `cancel()` is idempotent: calling it twice is
not an error, but no second signal is sent.

### 4.6 Event mapping

ACP's `SessionUpdate` is an open enum (`#[non_exhaustive]`), so the match is exhaustive plus a fallback:

| ACP `SessionUpdate` | `AgentEvent` | Note |
| --- | --- | --- |
| `AgentMessageChunk` (`ContentBlock::Text`) | `TextDelta` | non-text content is dropped and debug-logged |
| `AgentThoughtChunk` (`ContentBlock::Text`) | `ThoughtDelta` | agents without reasoning simply never send it |
| `ToolCall` | `ToolStarted { call_id, normalized_name }` | normalization in 4.7 |
| `ToolCallUpdate` (status becomes `Completed` / `Failed`) | `ToolCompleted { call_id, ok }` | emitted once, only at the terminal status |
| anything else (`Plan`, `AvailableCommandsUpdate`, `CurrentModeUpdate`, `UsageUpdate`, ...) | not mapped | counted at `debug`, never enters the stream |
| `PromptResponse.stop_reason == EndTurn` | `Completed` | emitted when `prompt()` returns |
| other `stop_reason` (`Cancelled` / `Refusal` / `MaxTokens` / `MaxTurnRequests`) | `Failed { message }` | message names the stop reason only, never prompt content |

Ordering guarantees: for one `call_id`, `ToolStarted` always precedes `ToolCompleted`; `Completed` /
`Failed` is the last event of the turn. When `event_tx` is closed, pushing stops (`try_send` failure is
detected) instead of blocking the agent's read loop.

### 4.7 `call_mcp_tool` normalization

Permission decisions only ever see `mcp__<server>__<tool>`. Detection and parsing rules
(`kernel/tool_name.rs`, pure functions):

1. **Detect the wrapper**: `ToolCall.name` is present and equals `call_mcp_tool` (lowercase comparison).
   When `name` is missing, **do not guess**: treat it as an ordinary tool name (used verbatim as
   `normalized_name`, with the permission layer deciding) and never infer it from `title`.
2. **Parse the structured arguments**: parse `ToolCall.raw_input` as a JSON object and take `server` and
   `tool`; if neither exists, try the aliases `serverName` / `toolName`. If both spellings appear with
   different values, treat it as invalid instead of guessing which one wins.
3. **Validate each segment**: match `^[a-zA-Z0-9._-]+$` (spec §5.1), length 1-64, and **must not contain
   `__`**. The last rule is an addition beyond the spec regex: with `server = "a__b"`,
   `mcp__a__b__tool` collides with `server = "a"`, `tool = "b__tool"`, so two different tools would become
   one permission object. Reject it.
4. **Join**: `format!("mcp__{server}__{tool}")`.
5. **Failure means HardDeny**: do not execute, never fall back to the raw tool name, write a security
   audit log (`tracing::warn!` with `session_id` / `call_id` / raw name and **never** the `raw_input`
   body), and return `PermissionError::InvalidToolName`. The permission handler is **not called at all**
   in this case, so "ask a human once and it is allowed" cannot become a bypass.

Permission request mapping (`session/request_permission` → `PermissionHandler::decide`):

- `AllowOnce` → pick the option whose kind is `PermissionOptionKind::AllowOnce`;
- `Deny` → prefer `RejectOnce`, else `RejectAlways`, else reply `Cancelled`;
- always select **by option kind**, never by position and never by option title, because titles come from
  the agent and are untrusted;
- a permission request arriving while cancelling is answered with `Cancelled`, as the protocol requires.

**Trust boundary (must be documented)**: under ACP the agent executes tools itself, so the client's only
enforcement point is the answer to `session/request_permission`. An agent that executes anyway after a
denial has left the protocol's assumptions, and this Runtime does not (and cannot) intercept it inside the
process; Phase 2's MCP Scoped Token adds server-side verification that closes this gap.

### 4.8 Effort

ACP agents have no unified effort interface: `supports_dynamic_effort()` returns `false` and `set_effort()`
returns `Ok(())` while `tracing::debug!` records the ignored tier (spec §2.3). Stuffing the tier into a
prompt prefix is explicitly not done: it pollutes user input and cannot be audited.

## 5. ModelProviderEngine

### 5.1 HTTP and streaming

- `reqwest` (`default-features = false`, `rustls-tls`, `json`, `stream`): no OpenSSL, fewer cross-compile
  and system-dependency problems. Only the `llm` adapter uses `reqwest`; `contracts/` and `kernel/` never
  mention it (the gate already enforces that).
- Endpoint: `POST {base_url}/chat/completions` with `stream: true` and, when supported,
  `stream_options.include_usage`.
- SSE parsing: line-based, `data: ` prefix, terminated by `[DONE]`; `delta.content` → `TextDelta`;
  `delta.reasoning_content` (used by some compatible implementations) → `ThoughtDelta`, where the field
  name comes from configuration (`reasoning_field`) and is not parsed when unset.
- Timeouts: connect and per-request totals come from configuration (120 s default) and map to
  `AgentError::Timeout`.

### 5.2 Tool-calling loop

```
loop step in 0..max_steps:
    request(messages, tools, effort?) -> streamed events
    if the response contains tool_calls:
        for each tool_call:
            normalized = the normalized name (already mcp__<server>__<tool>, or a built-in name)
            ToolExecutor::execute(...)   <- the only execution entry point (Phase 2 replaces it with MCP + permission interceptor)
            append the tool result as a role=tool message
        continue
    else: break
```

- `max_steps` defaults to 8 and is configurable; exceeding it returns
  `AgentError::ToolLoopExceeded { steps }` (a new variant). Exceeding the limit is a **failure**, not a
  silent half-finished answer.
- Every iteration checks the cancellation token first; after `cancel()` no new HTTP request is issued.
- On providers that support it, `set_effort` changes the `reasoning_effort` of subsequent requests; the
  request already in flight is not modified.

### 5.3 `ToolExecutor` (Port added by this RFC)

```rust
pub struct ToolCallRequest { pub call_id: String, pub normalized_name: String,
                             pub arguments_json: String }          // raw JSON text, not Value
pub struct ToolCallOutcome { pub ok: bool, pub output_json: String }

#[async_trait]
pub trait ToolExecutor: Send + Sync {
    async fn execute(&self, request: &ToolCallRequest) -> Result<ToolCallOutcome, ToolError>;
}
```

JSON travels as `String` rather than `serde_json::Value`: §4.6 says "do not use unconstrained `Value` as a
core contract", and putting `Value` on a Port signature would institutionalize unconstrained payloads.
Boundary adapters parse it themselves.

In Phase 1 the `ToolExecutor` implementation lives in tests (scripted tool sets); production assembly
arrives with MCP in Phase 2. This is intentional: Phase 1 acceptance is "the loop structure and the
degradation semantics are correct", not "the real tool chain works".

### 5.4 `reasoning_effort` capability negotiation

Lookup by `(provider_kind, model family)`; anything not found is **unsupported**:

| Provider kind | Model family | `reasoning_effort` | Value mapping |
| --- | --- | --- | --- |
| `openai` | `o*`, `gpt-5*` | supported | `low` / `medium` / `high` |
| `openai` | others | unsupported | — |
| `openai-compatible` | config declares `supports_reasoning_effort = true` | supported | as above |
| `openai-compatible` | not declared | unsupported | — |

When unsupported: the field is **absent from the request**, `set_effort` returns `Ok(())`, and a `debug`
log records the ignored tier. The table is a whitelist, not a blacklist: new providers are unsupported
until the table says otherwise, which prevents "pass it and hope".

## 6. Safety boundary summary

| Boundary | Enforcement point | Handling of bypass paths |
| --- | --- | --- |
| Environment isolation | child `env_clear` + allowlist | no "inherit host environment" switch exists |
| Profile isolation | `HOME` / `XDG_*` pointed at `${data_dir}/agents/<name>/home` | only an explicit `profile_dir`, and the resolved path is logged |
| Tool permission | `session/request_permission` answer + normalized name | invalid names skip the permission layer and are HardDenied |
| Credentials | config carries env var **names**; values injected at spawn | logs and events only ever contain names |
| Cancellation | `CancellationToken` through prompt / stream read / tool loop | checked every iteration and every read |
| Process reaping | stdin EOF → TERM → KILL, process group | no code path that kills only the direct child |

Logging red line: no prompt, no model output, no `raw_input` body, no secret values.

## 7. Dependency and gate impact

| crate | Phase | Purpose | Notes |
| --- | --- | --- | --- |
| `agent-client-protocol` | Phase 1 | ACP | `default-features = false`, no feature enabled |
| `reqwest` | Phase 1 | LLM | `default-features = false` + `rustls-tls` / `json` / `stream` |
| `tokio-util` | from Phase 1 | `compat` (futures IO traits for `ByteStreams`), `CancellationToken` | already on the Phase 0 base list |
| `serde_json` | Phase 1 | promoted from dev-dependency to a real dependency | already on the Phase 0 allowlist |
| `toml` | **not added** | configuration file parsing | see "Unresolved questions" |

`agent-client-protocol` and `reqwest` land in Phase 1, consistent with spec §15.2. Before Phase 1 starts,
the gate's dependency allowlist must be **phased**: while it stays a hard-coded "Phase 0" constant, any
new dependency fails immediately, and relaxing the constant would turn Phase 1 dependencies into
"allowed in Phase 0 too", which makes the gate meaningless.

## 8. Test plan (spec §17.2)

| Case | Level | Approach |
| --- | --- | --- |
| ACP child exits immediately | integration | fake agent (`tests/acp_process.rs::an_agent_that_exits_immediately_reports_its_status_and_stderr_size`): writes stderr and exits; assert that the engine startup error contains the exit status and the stderr size and does not contain the stderr text |
| ACP handshake timeout | integration | fake agent: read stdin but never answer; `HANDSHAKE_TIMEOUT` set to 100 ms |
| ACP stderr is withheld | integration | fixture agent (`sensitive_output_boundary::child_process::acp_agent_stderr_with_a_credential_reaches_no_output`): writes credentials to stderr, then exits or stays silent; assert that no rendered form of the startup error and no `tracing` field carries the text, and that the size is reported. Unit test (`adapters::engines::acp::process::tests::stderr_tally_reports_only_the_size`): the count reports the size only and saturates on a flood |
| Tool name normalization | unit | `call_mcp_tool` with legal / alias / conflicting / containing `__` / illegal chars / too long |
| Invalid name HardDeny | unit | assert the permission handler was **not called** and `InvalidToolName` is returned |
| Environment isolation | integration | fake agent prints its environment; assert host-only variables are absent and HOME points at the isolated directory |
| Teardown order | integration | fake agent ignores EOF and SIGTERM; assert escalation to SIGKILL and that `close()` returns within budget |
| Tool loop | unit | scripted `ToolExecutor`: converges after two tool rounds; assert the message sequence |
| `max_steps` exceeded | unit | executor that always returns a tool call; assert `ToolLoopExceeded` |
| `reasoning_effort` downgrade | unit | fake HTTP endpoint asserts the request body has **no** such field; and has the right value when supported |
| Routing and fallback | unit | registry plus two fake engines: normal route, unregistered, health-check failure, fallback event |
| No silent switching | compile time | the Router returns no wrapper Session; `AgentSession` has no "switch engine" method (the code is the proof) |

All fake agents and fake HTTP endpoints use `tempfile::TempDir` and the loopback interface; they never
depend on CLIs installed on the developer machine or on real API keys. Results of manual runs against real
Claude Code / Codex are reported separately and are not part of automated acceptance.

# Drawbacks

- **Owning the transport means owning the protocol lifecycle.** Giving up `AcpAgent` also gives up what it
  already did: process-group reaping, stderr-tail errors, graceful exit on stdin EOF, draining pending
  output. Phase 1 reimplements and tests all of it, which is real extra cost. What it buys is that spec §5
  isolation is not watered down.
- **Not wrapping the Session makes "session migration" hard.** If cross-engine migration is ever needed
  (continue in LLM after ACP dies), it needs a redesign and a new RFC. That is deliberate: the risk of
  silent switching costs more than the ability to migrate.
- **One more `DomainEvent` variant.** Phase 4's `task_events` and recovery logic must understand it, a
  long-term contract burden.
- **The capability table is maintained by hand.** A provider adding `reasoning_effort` support does not
  take effect until someone edits the table in a PR.
- **Phase 1's `ToolExecutor` has no production implementation.** Only test implementations exist; "the tool
  loop really does work" waits for Phase 2.

# Rationale and alternatives

**Alternative 1: use `AcpAgent` (`process` feature) as-is.** Least code; the SDK already handles process
groups and stderr. Rejected because `AcpAgentConfig` has no `env_clear` and no `current_dir`, so the host
environment and profile leak into the child, violating §5 items 2-4. Unless upstream adds both (an issue
upstream is worth filing), this is not acceptable.

**Alternative 2: wrap the launch in `env -i`.** Not portable (no `env` on Windows), and it delegates
isolation to another executable, which makes audits opaque. Rejected.

**Alternative 3: EngineSelector returns a wrapper Session that can switch at runtime.** Flexible. Rejected
because the spec forbids silent switching, and an implementation that can switch will eventually be used
to switch (especially once fallback needs appear). Making the capability impossible is cheaper than
expecting discipline.

**Alternative 4: use the `Lines` transport instead of `ByteStreams`.** Both can carry stdio; `ByteStreams`
already includes UTF-8 tolerance and a graceful finish hook, which saves code. `ByteStreams` chosen.

**Alternative 5: bring in MCP (`rmcp`) during Phase 1.** Rejected: spec §16 puts `rmcp` in Phase 2, and
Phase 1 acceptance excludes the real tool chain; pulling it forward would mix two phases' acceptance.

**Impact of not doing this:** Phase 1 cannot ship, every later phase (MCP, Tracks, persistence) lacks a
working session layer, and the ACP isolation gap would remain in the code as "make it run first".

# Prior art

- The ACP SDK's `yolo_one_shot_client` example shows the minimal client with `Client.v1()` + `AcpAgent`;
  this design keeps its protocol order (initialize → session/new → prompt) and replaces only the transport.
- Several IDEs and desktop clients drive Codex and Claude Code as child processes the same way: **one
  stdio command is one agent**, with zero per-agent code. Launch commands: Claude Code via
  `npx -y @zed-industries/claude-code-acp`, Codex via `npx -y @agentclientprotocol/codex-acp` (formerly
  `@zed-industries/codex-acp`), Gemini CLI via `gemini --acp`. On Windows, spawning `npx` directly fails;
  a `.cmd` shim or `cmd /c` is required — documented in the configuration guide rather than guessed in code.
- Inside the project, Phase 0's `EffortRouter` already established "unsupported capability returns
  `Ok(())` and logs at debug"; the `reasoning_effort` downgrade follows the same semantics instead of
  inventing a second style.

# Unresolved questions

1. **When the configuration file lands.** This RFC describes the target shape in TOML, but Phase 1 only
   builds it from environment variables to avoid adding `toml` in Phase 1. Parsing configuration files fits
   the persistence phase together with `[storage]`; if review requires a config file earlier, Phase 1 must
   add `toml` plus an allowlist entry.
2. **Whether the first ACP agents' default commands should be hard-coded.** This RFC ships `acp:claude-code`
   and `acp:codex` presets whose commands can be overridden. If review prefers empty defaults (users must
   configure explicitly), it is more conservative but a worse first-run experience.
3. **The default `profile_dir` strategy.** An isolated HOME means the CLI asks to log in on first run.
   Whether to ship a **recommended** (not default) snippet such as
   `profile_dir = "<host HOME>/.claude"` needs a documentation decision.
4. **Whether `DomainEvent::EngineFallback` belongs in the Task event ledger.** This RFC assumes yes (Phase 4
   needs a traceable routing fact); if review sees it as operational logging only, it should be plain
   `tracing` and stay out of the ledger.
5. **LLM provider scope for the first release.** This RFC commits to OpenAI official plus compatible
   endpoints that explicitly declare the capability; which specific ones get verified is stated in the
   implementation PR, not in this RFC's acceptance scope.

# Future possibilities

- **Session migration**: hand context back to the LLM after ACP crashes. Needs its own RFC: it is really
  "cross-engine context serialization and responsibility transfer", which directly conflicts with this
  RFC's immutable binding and must be designed explicitly.
- **ACP over network transports** (TCP / Unix socket): `ByteStreams` accepts any `AsyncRead`/`AsyncWrite`,
  so only the spawn part changes.
- **Real effort negotiation**: if ACP upstream introduces session modes or an effort semantic, `AcpEngine`
  can flip `supports_dynamic_effort()` to `true` without an interface change.
- **Permission inside `ToolExecutor`**: Phase 2 replaces it with a composite "MCP + Scoped Token + permission
  interceptor" implementation; the Port shape stays, the implementation thickens.

# Amendments

- 2026-12-14: initial version (#12).
- 2026-12-26 (octog/octog#74): the standard error of the ACP agent is no longer kept or returned. "What
  users see", section 4.4 and the test plan now describe the current behaviour: the startup error and the
  log field report the exit status and the size of the standard error (`[withheld: N bytes]`), and no text.
  The text comes from an untrusted process and can carry credentials. The intent of the earlier 8 KiB cap is
  kept in a stronger form: only a counter is kept, so a flood costs no memory.

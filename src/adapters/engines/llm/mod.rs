// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Model-provider engine: calls an OpenAI-compatible endpoint directly (RFC 0012 §5).
//!
//! # Why the tool loop lives here
//!
//! A provider that supports tool calling does not run tools; it asks for them and stops. The
//! caller therefore has to drive the loop: send the request, execute the calls, append the results
//! and send again until the model answers in text. Putting that loop in the core would mean the
//! core knows a wire-format detail, so it lives in the adapter and the core only sees
//! [`AgentEvent`]s and a final string.
//!
//! # What is deliberately absent
//!
//! No retries: retrying a request whose body already reached the provider can double-charge a
//! model and duplicate side effects. No tool implementations: Phase 1 has no tool chain, so the
//! engine takes an optional [`ToolExecutor`] and refuses to pretend a call succeeded without one.

pub mod capability;
pub mod config;
mod stream;

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::contracts::errors::{AgentError, EngineError, PermissionError, ToolError};
use crate::contracts::events::AgentEvent;
use crate::contracts::models::EffortTier;
use crate::contracts::ports::{
    AgentSession, ExecutionEnginePort, SessionOptions, ToolCallOutcome, ToolCallRequest,
    ToolExecutor,
};
use crate::kernel::tool_name::normalize_tool_call;

use self::config::{LlmEngineConfig, ProviderKind};
use self::stream::{CompleteToolCall, SseDecoder, SseLine, ToolCallBuffer, parse_delta};

/// Longest provider error message quoted back in an error, in characters.
const PROVIDER_MESSAGE_CAP: usize = 300;

/// Session identifier source, unique per process.
static SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Engine adapter for OpenAI-compatible endpoints.
pub struct ModelProviderEngine {
    id: String,
    config: LlmEngineConfig,
    executor: Option<Arc<dyn ToolExecutor>>,
    client: reqwest::Client,
}

impl std::fmt::Debug for ModelProviderEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelProviderEngine")
            .field("id", &self.id)
            .field("model", &self.config.model())
            .field("provider", &self.config.provider_kind().as_str())
            .field("has_executor", &self.executor.is_some())
            .finish_non_exhaustive()
    }
}

impl ModelProviderEngine {
    /// Builds an engine, validating its configuration eagerly.
    ///
    /// `executor` is `None` until the tool chain exists; a model that asks for a tool in that state
    /// is a protocol violation, not something to paper over (see [`LlmSession::prompt`]).
    pub fn new(
        id: impl Into<String>,
        config: LlmEngineConfig,
        executor: Option<Arc<dyn ToolExecutor>>,
    ) -> Result<Self, AgentError> {
        let id = id.into();
        config.validate(&id)?;
        let client = reqwest::Client::builder()
            .timeout(config.request_timeout_value())
            .build()
            .map_err(|error| {
                startup_failed(&id, format!("cannot build the HTTP client: {error}"))
            })?;
        Ok(Self {
            id,
            config,
            executor,
            client,
        })
    }

    /// Configuration this engine was built with.
    pub fn config(&self) -> &LlmEngineConfig {
        &self.config
    }
}

#[async_trait]
impl ExecutionEnginePort for ModelProviderEngine {
    fn id(&self) -> &str {
        &self.id
    }

    /// The wire dialect names the vendor only for OpenAI itself; a "compatible" endpoint is
    /// some other vendor octog cannot name, so it stays undeclared rather than guessed.
    fn vendor(&self) -> &str {
        match self.config.provider_kind() {
            ProviderKind::OpenAi => "openai",
            ProviderKind::OpenAiCompatible => "",
        }
    }

    async fn create_session(
        &self,
        options: SessionOptions,
    ) -> Result<Box<dyn AgentSession>, AgentError> {
        // RFC 0006 §2.5: side-effecting or unproven direct MCP mounts are rejected before any
        // Session is established, even for callers that bypass the Engine router.
        options
            .validate_direct_mcp_mounts()
            .map_err(AgentError::Permission)?;
        // Model selection is per Session: `options.model` overrides the engine default, which is
        // what lets one engine serve several models without a second registration.
        let config = match &options.model {
            Some(model) if !model.trim().is_empty() && model != self.config.model() => {
                self.config.clone().with_model(model.clone())
            }
            _ => self.config.clone(),
        };
        Ok(Box::new(LlmSession::new(
            &self.id,
            config,
            self.client.clone(),
            self.executor.clone(),
            options.effort,
        )))
    }

    async fn health_check(&self) -> Result<(), AgentError> {
        self.config.validate(&self.id)?;
        if let Some(variable) = self.config.api_key_variable()
            && std::env::var_os(variable).is_none()
        {
            return Err(AgentError::Engine(EngineError::Unhealthy {
                engine: self.id.to_string(),
                reason: format!("credential variable `{variable}` is not set"),
            }));
        }
        // No network probe: a liveness call to the provider would spend tokens on every startup
        // and cannot distinguish "the endpoint is down" from "this key is rate limited".
        Ok(())
    }

    fn supports_dynamic_effort(&self) -> bool {
        capability::supports_reasoning_effort(
            self.config.provider_kind(),
            self.config.model(),
            self.config.declares_reasoning_effort(),
        )
    }
}

/// One Session's conversation and budget.
pub struct LlmSession {
    engine_id: String,
    session_id: String,
    config: LlmEngineConfig,
    client: reqwest::Client,
    executor: Option<Arc<dyn ToolExecutor>>,
    messages: Mutex<Vec<Message>>,
    effort: Mutex<EffortTier>,
    /// The turn that is running, if any.
    ///
    /// Holding this slot is what keeps one Session to one turn. Two turns on one conversation do
    /// not merely race on a `Mutex`: each records a rollback checkpoint, so a turn that fails
    /// truncates the transcript to a length the other turn has already grown past, deleting its
    /// messages. A second `prompt()` is refused instead of queued — the adapter does not silently
    /// serialize turns the caller never asked to serialize, and a caller that got an answer for
    /// the wrong prompt would have no way to notice.
    ///
    /// The cancellation token lives in the slot rather than on the Session, so `cancel()` stops
    /// the turn it was issued for and the next turn starts with a fresh one. A Session-wide token
    /// would stay cancelled forever and turn every later prompt into `Cancelled`.
    turn: Mutex<Option<ActiveTurn>>,
    closed: AtomicBool,
}

/// A turn in flight and the token that stops it.
struct ActiveTurn {
    cancel: CancellationToken,
}

/// Clears the active-turn slot however the turn ends, including an early return.
struct TurnSlot<'a> {
    slot: &'a Mutex<Option<ActiveTurn>>,
}

impl Drop for TurnSlot<'_> {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.slot.lock() {
            *slot = None;
        }
    }
}

impl std::fmt::Debug for LlmSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmSession")
            .field("engine_id", &self.engine_id)
            .field("session_id", &self.session_id)
            .field("model", &self.config.model())
            .finish_non_exhaustive()
    }
}

impl LlmSession {
    fn new(
        engine_id: &str,
        config: LlmEngineConfig,
        client: reqwest::Client,
        executor: Option<Arc<dyn ToolExecutor>>,
        effort: EffortTier,
    ) -> Self {
        Self {
            engine_id: engine_id.to_string(),
            session_id: next_session_id(engine_id),
            config,
            client,
            executor,
            messages: Mutex::new(Vec::new()),
            effort: Mutex::new(effort),
            turn: Mutex::new(None),
            closed: AtomicBool::new(false),
        }
    }

    /// Claims the Session's single turn slot, or refuses because another turn owns it.
    fn begin_turn(&self) -> Result<(CancellationToken, TurnSlot<'_>), AgentError> {
        let mut slot = self.turn.lock().map_err(|_| AgentError::Protocol {
            reason: "the session's turn state is poisoned".to_string(),
        })?;
        if slot.is_some() {
            return Err(AgentError::SessionBusy {
                session_id: self.session_id.clone(),
            });
        }
        let cancel = CancellationToken::new();
        *slot = Some(ActiveTurn {
            cancel: cancel.clone(),
        });
        drop(slot);
        Ok((cancel, TurnSlot { slot: &self.turn }))
    }

    /// Cancels the running turn, if there is one.
    fn cancel_active_turn(&self) {
        let token = self
            .turn
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|turn| turn.cancel.clone()));
        if let Some(token) = token {
            token.cancel();
        }
    }

    /// The `reasoning_effort` value to send, if this model accepts one.
    fn effort_field(&self) -> Option<&'static str> {
        let supported = capability::supports_reasoning_effort(
            self.config.provider_kind(),
            self.config.model(),
            self.config.declares_reasoning_effort(),
        );
        if !supported {
            return None;
        }
        self.effort.lock().ok().map(|tier| (*tier).as_str())
    }

    /// Sends one streaming request and returns what that turn produced.
    async fn stream_turn(
        &self,
        sink: &EventSink,
        cancel: &CancellationToken,
    ) -> Result<Turn, AgentError> {
        if cancel.is_cancelled() {
            return Err(AgentError::Cancelled);
        }

        let body = self.request_body();
        let mut request = self
            .client
            .post(self.config.completions_url())
            .json(&body)
            .timeout(self.config.request_timeout_value());

        if let Some(variable) = self.config.api_key_variable() {
            // Read at request time and kept out of every log line: only the variable name is
            // recorded anywhere.
            let key = std::env::var(variable).map_err(|_| {
                AgentError::Engine(EngineError::Unhealthy {
                    engine: self.engine_id.to_string(),
                    reason: format!("credential variable `{variable}` is not set"),
                })
            })?;
            request = request.bearer_auth(key);
        }

        let mut response = self
            .cancellable(cancel, request.send())
            .await?
            .map_err(|error| {
                if error.is_timeout() {
                    AgentError::Timeout {
                        millis: u64::try_from(self.config.request_timeout_value().as_millis())
                            .unwrap_or(u64::MAX),
                    }
                } else {
                    AgentError::Engine(EngineError::Unhealthy {
                        engine: self.engine_id.to_string(),
                        reason: format!("request to the provider failed: {error}"),
                    })
                }
            })?;

        if !response.status().is_success() {
            let status = response.status();
            let detail = match self.cancellable(cancel, response.text()).await {
                Ok(Ok(detail)) => detail,
                Err(error @ AgentError::Cancelled) => return Err(error),
                Ok(Err(error)) if error.is_timeout() => {
                    return Err(AgentError::Timeout {
                        millis: u64::try_from(self.config.request_timeout_value().as_millis())
                            .unwrap_or(u64::MAX),
                    });
                }
                _ => String::new(),
            };
            return Err(AgentError::Protocol {
                reason: format!(
                    "provider returned HTTP {status}{}",
                    provider_message(&detail)
                ),
            });
        }

        let mut decoder = SseDecoder::default();
        let mut calls = ToolCallBuffer::default();
        let mut text = String::new();
        let mut finish_reason = None;
        let mut done = false;

        while !done {
            let chunk = match self.cancellable(cancel, response.chunk()).await? {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(error) => {
                    return Err(if error.is_timeout() {
                        AgentError::Timeout {
                            millis: u64::try_from(self.config.request_timeout_value().as_millis())
                                .unwrap_or(u64::MAX),
                        }
                    } else {
                        AgentError::Protocol {
                            reason: format!("stream broke: {error}"),
                        }
                    });
                }
            };
            let lines = decoder
                .push(&chunk)
                .map_err(|reason| AgentError::Protocol { reason })?;
            done = self.consume(lines, &mut calls, &mut text, &mut finish_reason, sink)?;
        }
        if !done {
            let lines = decoder
                .finish()
                .map_err(|reason| AgentError::Protocol { reason })?;
            // A clean HTTP EOF can still truncate the provider turn. Flush an unterminated
            // final line before rejecting it, and never execute a partial tool call.
            if !self.consume(lines, &mut calls, &mut text, &mut finish_reason, sink)? {
                return Err(AgentError::Protocol {
                    reason: "stream ended before [DONE] or finish_reason".to_string(),
                });
            }
        }

        check_finish_reason(finish_reason.as_deref(), &text)?;

        Ok(Turn {
            text,
            tool_calls: calls
                .finish()
                .map_err(|reason| AgentError::Protocol { reason })?,
        })
    }

    /// Awaits `future` unless the turn is cancelled first.
    ///
    /// Checking the token between chunks is not enough: a provider that stops sending bytes
    /// mid-stream never reaches the next check, so `cancel()` would wait for the request timeout
    /// instead of ending the turn. The same applies to the initial request and to a tool call the
    /// model asked for, which can run for a long time.
    async fn cancellable<T>(
        &self,
        cancel: &CancellationToken,
        future: impl Future<Output = T>,
    ) -> Result<T, AgentError> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(AgentError::Cancelled),
            value = future => Ok(value),
        }
    }

    /// Applies decoded lines; returns whether the stream said it was done.
    fn consume(
        &self,
        lines: Vec<SseLine>,
        calls: &mut ToolCallBuffer,
        text: &mut String,
        finish_reason: &mut Option<String>,
        sink: &EventSink,
    ) -> Result<bool, AgentError> {
        for line in lines {
            let payload = match line {
                SseLine::Done => return Ok(true),
                SseLine::Data(payload) => payload,
            };
            let delta = parse_delta(&payload, self.config.reasoning_field_value())
                .map_err(|reason| AgentError::Protocol { reason })?;
            if let Some(chunk) = delta.text {
                text.push_str(&chunk);
                sink.send(AgentEvent::TextDelta { text: chunk });
            }
            if let Some(reasoning) = delta.reasoning {
                sink.send(AgentEvent::ThoughtDelta { text: reasoning });
            }
            if !delta.tool_calls.is_empty() {
                calls.absorb(&delta.tool_calls);
            }
            if delta.finish_reason.is_some() {
                *finish_reason = delta.finish_reason;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Builds the request body for the next round of the conversation.
    fn request_body(&self) -> Value {
        let messages = self
            .messages
            .lock()
            .map(|messages| messages.clone())
            .unwrap_or_default();

        let mut body = json!({
            "model": self.config.model(),
            "stream": true,
            "messages": messages,
        });
        // `stream_options.include_usage` is not sent: it is the one field whose rejection is
        // provider-specific, and token accounting is Phase 4 work, not a reason to fail a turn.
        if let Some(effort) = self.effort_field() {
            body["reasoning_effort"] = json!(effort);
        }
        body
    }

    /// Records the assistant message that asked for tools, so the transcript stays consistent.
    fn record_assistant_tool_turn(&self, text: &str, calls: &[CompleteToolCall]) {
        let message = Message {
            role: "assistant",
            content: (!text.is_empty()).then(|| text.to_string()),
            tool_calls: calls
                .iter()
                .map(|call| ToolCallMessage {
                    id: call.id.clone(),
                    kind: "function",
                    function: FunctionCall {
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                    },
                })
                .collect(),
            tool_call_id: None,
        };
        self.push_message(message);
    }

    /// Executes one call and returns the text to feed back to the model.
    async fn execute_tool(
        &self,
        call: &CompleteToolCall,
        sink: &EventSink,
        cancel: &CancellationToken,
    ) -> Result<(), AgentError> {
        let tool =
            normalize_tool_call(Some(&call.name), Some(&call.arguments)).map_err(|error| {
                AgentError::Permission(PermissionError::InvalidToolName {
                    name: call.name.clone(),
                    reason: error.to_string(),
                })
            })?;

        sink.send(AgentEvent::ToolStarted {
            call_id: call.id.clone(),
            normalized_name: tool.name.clone(),
        });

        let executor = self.executor.as_ref().ok_or_else(|| AgentError::Protocol {
            reason: format!(
                "the model requested tool `{}` but no tool executor is configured",
                tool.name
            ),
        })?;

        let request = ToolCallRequest {
            call_id: call.id.clone(),
            normalized_name: tool.name.clone(),
            arguments_json: call.arguments.clone(),
        };
        let outcome = match self.cancellable(cancel, executor.execute(&request)).await? {
            Ok(outcome) => outcome,
            // A denial ends the turn: continuing would let the model retry a call the policy
            // already refused.
            Err(ToolError::Denied { tool, reason }) => {
                sink.send(AgentEvent::ToolCompleted {
                    call_id: call.id.clone(),
                    ok: false,
                });
                return Err(AgentError::Permission(PermissionError::Denied {
                    tool,
                    reason,
                }));
            }
            Err(ToolError::Unavailable) => {
                sink.send(AgentEvent::ToolCompleted {
                    call_id: call.id.clone(),
                    ok: false,
                });
                return Err(AgentError::Protocol {
                    reason: "the tool executor is unavailable".to_string(),
                });
            }
            // Cancellation ends the turn; the ledger holds either the confirmed `Cancelled` row
            // or leaves the row `Executing` for restart reconciliation.
            Err(ToolError::Cancelled { .. }) | Err(ToolError::CancellationUnconfirmed { .. }) => {
                sink.send(AgentEvent::ToolCompleted {
                    call_id: call.id.clone(),
                    ok: false,
                });
                return Err(AgentError::Cancelled);
            }
            // An ordinary tool failure is information for the model, not for the caller.
            Err(error) => ToolCallOutcome {
                ok: false,
                output_json: json!({ "error": error.to_string() }).to_string(),
            },
        };

        sink.send(AgentEvent::ToolCompleted {
            call_id: call.id.clone(),
            ok: outcome.ok,
        });
        self.push_message(Message {
            role: "tool",
            content: Some(outcome.output_json),
            tool_calls: Vec::new(),
            tool_call_id: Some(call.id.clone()),
        });
        Ok(())
    }

    fn push_message(&self, message: Message) {
        if let Ok(mut messages) = self.messages.lock() {
            messages.push(message);
        }
    }

    /// Number of messages recorded so far, used as a rollback checkpoint.
    fn history_len(&self) -> usize {
        self.messages
            .lock()
            .map(|messages| messages.len())
            .unwrap_or(0)
    }

    /// Drops every message recorded after a checkpoint.
    fn rollback_to(&self, checkpoint: usize) {
        if let Ok(mut messages) = self.messages.lock() {
            messages.truncate(checkpoint);
        }
    }
}

#[async_trait]
impl AgentSession for LlmSession {
    fn session_id(&self) -> &str {
        &self.session_id
    }

    async fn prompt(
        &self,
        input: String,
        event_tx: mpsc::Sender<AgentEvent>,
    ) -> Result<String, AgentError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(AgentError::SessionClosed {
                session_id: self.session_id.clone(),
            });
        }
        // Claim the turn before touching the transcript: a refusal must leave no trace, and the
        // rollback below is only safe while no other turn can grow the history.
        let (cancel, _slot) = self.begin_turn()?;

        let checkpoint = self.history_len();
        let sink = EventSink::new(event_tx);
        self.push_message(Message {
            role: "user",
            content: Some(input),
            tool_calls: Vec::new(),
            tool_call_id: None,
        });

        let result = self.run_turns(&sink, &cancel).await;
        if result.is_err() {
            // A turn that did not finish must not stay in the transcript. A half-written assistant
            // message with `tool_calls` and no matching `tool` replies makes every later request
            // invalid, and the caller was told the turn failed.
            self.rollback_to(checkpoint);
        }
        match &result {
            Ok(_) => sink.send(AgentEvent::Completed),
            Err(error) => sink.send(AgentEvent::Failed {
                message: error.to_string(),
            }),
        }
        result
    }

    async fn set_effort(&self, tier: EffortTier) -> Result<(), AgentError> {
        let supported = capability::supports_reasoning_effort(
            self.config.provider_kind(),
            self.config.model(),
            self.config.declares_reasoning_effort(),
        );
        if let Ok(mut current) = self.effort.lock() {
            *current = tier;
        }
        if !supported {
            // Spec §2.3: accepted by the Runtime, ignored by the model. A request that is already
            // in flight keeps the effort it was sent with.
            debug!(
                engine = self.engine_id,
                model = self.config.model(),
                tier = tier.as_str(),
                "reasoning_effort is not supported by this model; the tier is ignored"
            );
        }
        Ok(())
    }

    async fn cancel(&self) -> Result<(), AgentError> {
        // Idempotent: cancelling a finished or idle Session is not an error. The token belongs to
        // the running turn, so this does not poison the next one.
        self.cancel_active_turn();
        Ok(())
    }

    async fn close(&self) -> Result<(), AgentError> {
        self.closed.store(true, Ordering::SeqCst);
        // A closed Session must not leave a turn streaming into a channel nobody will read.
        self.cancel_active_turn();
        Ok(())
    }
}

impl LlmSession {
    /// Runs the tool-calling loop until the model answers in text.
    async fn run_turns(
        &self,
        sink: &EventSink,
        cancel: &CancellationToken,
    ) -> Result<String, AgentError> {
        let max_steps = self.config.max_steps_value();
        for _ in 0..max_steps {
            let turn = self.stream_turn(sink, cancel).await?;
            if turn.tool_calls.is_empty() {
                if !turn.text.is_empty() {
                    self.push_message(Message {
                        role: "assistant",
                        content: Some(turn.text.clone()),
                        tool_calls: Vec::new(),
                        tool_call_id: None,
                    });
                }
                return Ok(turn.text);
            }

            self.record_assistant_tool_turn(&turn.text, &turn.tool_calls);
            for call in &turn.tool_calls {
                self.execute_tool(call, sink, cancel).await?;
            }
        }

        warn!(
            engine = self.engine_id,
            session = %self.session_id,
            steps = max_steps,
            "the model kept calling tools until the step budget was exhausted"
        );
        Err(AgentError::ToolLoopExceeded { steps: max_steps })
    }
}

/// What one streaming request produced.
struct Turn {
    text: String,
    tool_calls: Vec<CompleteToolCall>,
}

/// Delivery of streaming events to the caller.
///
/// Once the receiver is gone, pushing stops for good: the Port documents that a closed channel ends
/// event delivery, and retrying on every delta would just burn cycles to fail again.
struct EventSink {
    sender: mpsc::Sender<AgentEvent>,
    closed: AtomicBool,
}

impl EventSink {
    fn new(sender: mpsc::Sender<AgentEvent>) -> Self {
        Self {
            sender,
            closed: AtomicBool::new(false),
        }
    }

    fn send(&self, event: AgentEvent) {
        if self.closed.load(Ordering::Relaxed) {
            return;
        }
        if let Err(mpsc::error::TrySendError::Closed(_)) = self.sender.try_send(event) {
            self.closed.store(true, Ordering::Relaxed);
        }
    }
}

/// One message in the provider conversation.
#[derive(Debug, Clone, Serialize)]
struct Message {
    role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<ToolCallMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
}

/// A tool call echoed back in an assistant message.
#[derive(Debug, Clone, Serialize)]
struct ToolCallMessage {
    id: String,
    #[serde(rename = "type")]
    kind: &'static str,
    function: FunctionCall,
}

/// The call itself.
#[derive(Debug, Clone, Serialize)]
struct FunctionCall {
    name: String,
    arguments: String,
}

fn startup_failed(engine_id: &str, reason: String) -> AgentError {
    AgentError::Engine(EngineError::StartupFailed {
        engine: engine_id.to_string(),
        reason,
    })
}

/// Rejects a turn the provider truncated or filtered.
///
/// `length` and `content_filter` close the stream exactly like `stop`, so "the stream ended" is
/// not the same claim as "the answer is complete". Returning the partial text as a normal
/// completion hands the caller a truncated answer it cannot detect.
///
/// Other reasons are accepted: providers add new ones, and rejecting an unknown value would break
/// an endpoint that works.
fn check_finish_reason(reason: Option<&str>, text: &str) -> Result<(), AgentError> {
    match reason {
        Some("length") => Err(AgentError::Protocol {
            reason: format!(
                "the provider stopped at the token limit (finish_reason=length) after {} characters; the answer is incomplete",
                text.chars().count()
            ),
        }),
        Some("content_filter") => Err(AgentError::Protocol {
            reason: "the provider withheld the answer (finish_reason=content_filter)".to_string(),
        }),
        _ => Ok(()),
    }
}

/// Extracts `error.message` from a provider error body, bounded and without echoing the prompt.
fn provider_message(body: &str) -> String {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return String::new();
    };
    let Some(message) = value
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
    else {
        return String::new();
    };
    let message: String = message.chars().take(PROVIDER_MESSAGE_CAP).collect();
    format!(": {message}")
}

fn next_session_id(engine_id: &str) -> String {
    let count = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let name = engine_id
        .split_once(':')
        .map_or(engine_id, |(_, name)| name);
    // Unique without a database: a counter plus a timestamp is enough within one process, and the
    // engine name keeps the id readable in logs.
    format!("{name}-{nanos}-{count}")
}

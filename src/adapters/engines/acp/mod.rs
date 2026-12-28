// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! ACP engine: drives an external Agent CLI over the Agent Client Protocol (spec §2.2, §5).
//!
//! # Shape
//!
//! One Session owns one agent process and one protocol connection. That is the simplest mapping
//! that satisfies "closing a Session reclaims the whole process tree" (spec §5 item 9): there is no
//! shared process whose lifetime would have to be reference-counted, and no second Session that
//! could observe another Session's notifications.
//!
//! # Why the process is spawned here and not through the SDK
//!
//! The SDK's `AcpAgent` appends environment variables (`std_cmd.envs(...)`) but never clears them
//! and offers no `current_dir`, so using it would inherit the host environment and profile — a
//! direct violation of spec §5 items 2-4. This module spawns the child with `env_clear()`, an
//! explicit allowlist, an isolated HOME and its own process group, then hands the pipes to the SDK
//! through `ByteStreams`, which the SDK documents as the supported way to plug in a transport.

pub mod assembly;
pub mod config;
pub mod descriptor;
mod events;
pub mod plugin;
pub mod preset;
mod process;
pub mod readiness;
pub mod worker;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    AuthMethod, AuthState, AuthStatusRequest, AuthStatusResponse, AuthenticateRequest,
    CancelNotification, ContentBlock, InitializeRequest, PermissionOptionKind, PromptRequest,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    SelectedPermissionOutcome, SessionNotification, SessionUpdate, StopReason, TextContent,
};
use agent_client_protocol::{Agent, ByteStreams, Client};
use async_trait::async_trait;
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot};
use tokio::time::{Instant, timeout, timeout_at};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tracing::{debug, info, warn};

use crate::contracts::errors::{AgentError, EngineError};
use crate::contracts::events::AgentEvent;
use crate::contracts::harness::ReadinessReason;
use crate::contracts::models::{EffortTier, SessionId, TaskId, Track};
use crate::contracts::permissions::{PermissionDecision, PermissionRequest};
use crate::contracts::ports::SessionRole;
use crate::contracts::ports::{
    AgentSession, DenialExit, DenialSource, ExecutionEnginePort, PermissionDenial,
    PermissionHandler, SessionOptions, ToolOperationLedger,
};
use crate::kernel::json_digest::canonical_sha256;
use crate::kernel::permission::DenyAllTools;
use crate::kernel::tool_name::{NormalizedTool, normalize_tool_call};

use self::config::AcpEngineConfig;
use self::events::{Mapped, map_update};
use self::process::SpawnedAgent;

/// Number of commands a Session can queue before `prompt`/`close` have to wait.
const COMMAND_QUEUE: usize = 8;

/// How many tool-call names are remembered for permission requests that omit the name.
const NAME_CACHE_LIMIT: usize = 256;

/// Hand-off point for the Session identifier once the handshake completes.
///
/// Shared rather than moved into the connection closure on purpose: when an agent dies during the
/// handshake the SDK can fail **before** running that closure, and the caller would then get a
/// generic "connection ended" instead of the agent's own exit status and stderr size. Both parties take
/// the sender, and the first one to take it is the one that reports the outcome.
type HandshakeSlot = Arc<Mutex<Option<oneshot::Sender<Result<String, AgentError>>>>>;

/// Takes the handshake sender; `None` means the outcome was already reported.
fn take_handshake(slot: &HandshakeSlot) -> Option<oneshot::Sender<Result<String, AgentError>>> {
    slot.lock().ok().and_then(|mut slot| slot.take())
}

/// Reports the handshake outcome, if nobody has reported it yet.
fn report_handshake(slot: &HandshakeSlot, outcome: Result<String, AgentError>) {
    if let Some(sender) = take_handshake(slot) {
        let _ = sender.send(outcome);
    }
}

fn startup_failed(engine_id: &str, reason: String) -> AgentError {
    AgentError::Engine(EngineError::StartupFailed {
        engine: engine_id.to_string(),
        reason,
    })
}

/// The explanation carried by an error, without re-wrapping "engine error: ... failed to start".
fn failure_reason(error: &AgentError) -> String {
    match error {
        AgentError::Engine(EngineError::StartupFailed { reason, .. }) => reason.clone(),
        other => other.to_string(),
    }
}

/// Receives only call identity and normalized name, before the denial is returned.
type DenialObserver = Arc<dyn Fn(&str, &str) + Send + Sync>;

#[derive(Clone, Default)]
struct DenialAudit {
    ledger: Option<Arc<dyn ToolOperationLedger>>,
    observer: Option<DenialObserver>,
}

/// Engine adapter for external ACP agents.
pub struct AcpEngine {
    id: &'static str,
    config: AcpEngineConfig,
    permission: Arc<dyn PermissionHandler>,
    audit: DenialAudit,
}

impl AcpEngine {
    /// Builds an engine, validating its configuration eagerly.
    ///
    /// Eager validation keeps configuration errors out of the prompt path: a bad timeout or a
    /// missing environment variable name is reported when the runtime is assembled, not when the
    /// first user message arrives.
    pub fn new(
        id: &'static str,
        config: AcpEngineConfig,
        permission: Arc<dyn PermissionHandler>,
    ) -> Result<Self, AgentError> {
        config.validate(id)?;
        Ok(Self {
            id,
            config,
            permission,
            audit: DenialAudit::default(),
        })
    }

    /// Mark only engines installed in the existing interactive service router.
    pub(crate) fn for_service(mut self) -> Self {
        self.config = self.config.for_service();
        self
    }

    /// Attach the persistent refusal sink. A write failure can never release a call
    /// or notify the probe observer that a durable denial succeeded.
    pub fn with_denial_ledger(mut self, ledger: Arc<dyn ToolOperationLedger>) -> Self {
        self.audit.ledger = Some(ledger);
        self
    }

    /// Observe brain denials for the confinement audit. The observer has no authority
    /// to release a call and never receives arguments or model output.
    pub fn on_brain_denial(
        mut self,
        observer: impl Fn(&str, &str) + Send + Sync + 'static,
    ) -> Self {
        self.audit.observer = Some(Arc::new(observer));
        self
    }

    /// Launch configuration.
    pub fn config(&self) -> &AcpEngineConfig {
        &self.config
    }
}

/// Prints the id and command only: the permission handler is a trait object and printing it would
/// say nothing useful.
impl std::fmt::Debug for AcpEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpEngine")
            .field("id", &self.id)
            .field("command", &self.config.command())
            .finish()
    }
}

#[async_trait]
impl ExecutionEnginePort for AcpEngine {
    fn id(&self) -> &'static str {
        self.id
    }

    fn vendor(&self) -> &str {
        self.config.vendor_value().unwrap_or("")
    }

    async fn create_session(
        &self,
        options: SessionOptions,
    ) -> Result<Box<dyn AgentSession>, AgentError> {
        // Enforce the compiled role and direct mounts even for callers bypassing the router.
        options.validate()?;
        let session = AcpSession::connect(
            self.id,
            self.config.clone(),
            self.permission.clone(),
            self.audit.clone(),
            options,
        )
        .await?;
        Ok(Box::new(session))
    }

    async fn health_check(&self) -> Result<(), AgentError> {
        // Phase 1 checks reachability only: resolving the executable is cheap enough to run before
        // every Session while a full handshake probe would double startup cost. The resolution is
        // the same one `build_command` performs, so a health check cannot pass on a host where the
        // spawn would fail.
        if config::resolve_executable(self.config.command()).is_none() {
            return Err(AgentError::Engine(EngineError::Unhealthy {
                engine: self.id.to_string(),
                reason: format!(
                    "`{}` is not an executable file on PATH",
                    self.config.command()
                ),
            }));
        }
        Ok(())
    }
}

/// Commands the driver task accepts while the connection is live.
enum Command {
    /// Driver-owned first command. No session handle can request a later change.
    SetMode,
    Prompt {
        text: String,
        events: mpsc::Sender<AgentEvent>,
        reply: oneshot::Sender<Result<String, AgentError>>,
    },
    Cancel,
    Close {
        reply: oneshot::Sender<()>,
    },
}

/// An established ACP Session.
#[derive(Debug)]
pub struct AcpSession {
    session_id: String,
    closed: AtomicBool,
    commands: mpsc::Sender<Command>,
    finished: Arc<Notify>,
    shutdown_grace: Duration,
}

impl AcpSession {
    /// Starts the agent, performs the handshake and returns a ready Session.
    async fn connect(
        engine_id: &'static str,
        mut config: AcpEngineConfig,
        permission: Arc<dyn PermissionHandler>,
        audit: DenialAudit,
        options: SessionOptions,
    ) -> Result<Self, AgentError> {
        let workdir = PathBuf::from(&options.workdir);
        if !workdir.is_absolute() {
            return Err(AgentError::Engine(EngineError::StartupFailed {
                engine: engine_id.to_string(),
                reason: format!("workdir must be absolute, got {}", workdir.display()),
            }));
        }

        let mut options = options;
        let profile = config.prepare_session(engine_id, &mut options)?;
        let (commands_tx, commands_rx) = mpsc::channel(COMMAND_QUEUE);
        let (ready_tx, ready_rx) = oneshot::channel();
        let ready: HandshakeSlot = Arc::new(Mutex::new(Some(ready_tx)));
        let state = DriverState {
            engine_id,
            config: config.clone(),
            workdir,
            track: options.track,
            options,
            session_id: Arc::new(Mutex::new(None)),
            events: Arc::new(Mutex::new(None)),
            lost_tool_event: AtomicBool::new(false),
            text: Arc::new(Mutex::new(String::new())),
            names: Arc::new(Mutex::new(HashMap::new())),
            permission,
            audit,
        };
        let finished = Arc::new(Notify::new());
        let reclaimed = finished.clone();
        let driver = tokio::spawn(async move {
            run_driver(state, commands_rx, ready).await;
            drop(profile);
            reclaimed.notify_one();
        });

        let session_id = match ready_rx.await {
            Ok(Ok(session_id)) => session_id,
            Ok(Err(error)) => {
                // Reclaim the process tree before a failed CLI probe drops the runtime.
                let _ = driver.await;
                return Err(error);
            }
            Err(_) => {
                // Only reachable if the driver task was aborted before it could report.
                return Err(startup_failed(
                    engine_id,
                    "the agent connection ended before the handshake completed".to_string(),
                ));
            }
        };

        Ok(Self {
            session_id,
            closed: AtomicBool::new(false),
            commands: commands_tx,
            finished,
            shutdown_grace: config.shutdown_grace_value(),
        })
    }
}

#[async_trait]
impl AgentSession for AcpSession {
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

        let (reply_tx, reply_rx) = oneshot::channel();
        let sent = self
            .commands
            .send(Command::Prompt {
                text: input,
                events: event_tx,
                reply: reply_tx,
            })
            .await;
        if sent.is_err() {
            return Err(AgentError::SessionClosed {
                session_id: self.session_id.clone(),
            });
        }

        reply_rx.await.unwrap_or_else(|_| {
            Err(AgentError::SessionClosed {
                session_id: self.session_id.clone(),
            })
        })
    }

    async fn set_effort(&self, tier: EffortTier) -> Result<(), AgentError> {
        // Spec §2.3: ACP agents expose no unified effort control, so the request is accepted and
        // ignored instead of being smuggled into the prompt text.
        debug!(
            session = %self.session_id,
            tier = tier.as_str(),
            "acp engine ignores set_effort; the agent has no dynamic effort control"
        );
        Ok(())
    }

    async fn cancel(&self) -> Result<(), AgentError> {
        // Idempotent by design: cancelling a finished turn is not an error.
        let _ = self.commands.send(Command::Cancel).await;
        Ok(())
    }

    async fn close(&self) -> Result<(), AgentError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        // One deadline for the whole shutdown, not one per stage: the reply below waits on a
        // driver that can be stuck writing to a child which stopped reading, and a budget that
        // only starts after that wait would never bound the call it exists to bound.
        let deadline = Instant::now() + self.shutdown_grace * 3;

        let (reply_tx, reply_rx) = oneshot::channel();
        let sent = timeout_at(
            deadline,
            self.commands.send(Command::Close { reply: reply_tx }),
        )
        .await;
        if !matches!(sent, Ok(Ok(()))) {
            // The driver is gone, so there is nothing left to reclaim, or its queue is stuck past
            // the budget. Either way there is no useful state to wait for.
            warn!(
                session = %self.session_id,
                "the close request could not be delivered within the shutdown budget"
            );
            return Ok(());
        }
        if timeout_at(deadline, reply_rx).await.is_err() {
            warn!(
                session = %self.session_id,
                "the driver did not acknowledge the close request within the shutdown budget"
            );
        }
        // The driver may have acknowledged and still be reclaiming the process tree.
        if timeout_at(deadline, self.finished.notified())
            .await
            .is_err()
        {
            warn!(
                session = %self.session_id,
                "session close timed out waiting for the agent process to be reclaimed"
            );
        }
        Ok(())
    }
}

/// State shared between the driver task, the protocol handlers and the Session handle.
struct DriverState {
    engine_id: &'static str,
    config: AcpEngineConfig,
    workdir: PathBuf,
    track: Track,
    /// The Session's declared options; `session/new` is assembled from them once the agent's
    /// capabilities are known (RFC 0006 §2.6 item 4).
    options: SessionOptions,
    session_id: Arc<Mutex<Option<String>>>,
    events: Arc<Mutex<Option<mpsc::Sender<AgentEvent>>>>,
    /// A partial transcript can never attest this probe session.
    lost_tool_event: AtomicBool,
    text: Arc<Mutex<String>>,
    /// Names seen on `ToolCall` updates, so a permission request that omits the name can still be
    /// authorized by the name the agent already declared for that call.
    names: Arc<Mutex<HashMap<String, NormalizedTool>>>,
    permission: Arc<dyn PermissionHandler>,
    audit: DenialAudit,
}

impl DriverState {
    /// A refusal is final before attempting to persist it. Omit all raw bridge
    /// identifiers, arguments and error text from the durable record and logs.
    async fn audit_refusal(
        &self,
        request: &RequestPermissionRequest,
        session_hash: String,
        name: Option<&str>,
        exit: DenialExit,
    ) -> bool {
        let Some(ledger) = &self.audit.ledger else {
            return false;
        };
        let fields = &request.tool_call.fields;
        let row = PermissionDenial {
            source: DenialSource::Acp,
            scope_hash: canonical_sha256(&serde_json::json!(self.engine_id)),
            session_hash,
            call_hash: Some(canonical_sha256(&serde_json::json!(
                request.tool_call.tool_call_id.0.as_ref()
            ))),
            tool_hash: canonical_sha256(&serde_json::json!(name.or(fields.name.as_deref()))),
            input_hash: canonical_sha256(
                fields
                    .raw_input
                    .as_ref()
                    .unwrap_or(&serde_json::Value::Null),
            ),
            exit,
            timestamp_millis: millis(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default(),
            ),
        };
        if ledger.append_permission_denial(row).await.is_err() {
            warn!(
                engine = self.engine_id,
                "permission audit unavailable, call refused"
            );
            return false;
        }
        true
    }

    /// Run sessions accept no evidence or permission requests before mode acknowledgement.
    fn accepts(&self, id: &str) -> bool {
        !id.trim().is_empty()
            && self
                .session_id
                .lock()
                .is_ok_and(|current| current.as_deref() == Some(id))
    }

    /// Pushes one event to the current turn's sink, if any.
    fn emit(&self, event: AgentEvent) {
        let tool_event = matches!(
            &event,
            AgentEvent::ToolStarted { .. } | AgentEvent::ToolCompleted { .. }
        );
        let delivered = self
            .events
            .lock()
            .is_ok_and(|sink| sink.as_ref().is_some_and(|tx| tx.try_send(event).is_ok()));
        if !delivered {
            if tool_event {
                self.lost_tool_event.store(true, Ordering::SeqCst);
            }
            debug!("agent event sink is closed or full; the event was dropped");
        }
    }
}

/// Runs one agent process and one protocol connection for a single Session.
async fn run_driver(
    state: DriverState,
    mut commands: mpsc::Receiver<Command>,
    ready: HandshakeSlot,
) {
    let engine_id = state.engine_id;
    let (agent, stdin, stdout) =
        match SpawnedAgent::spawn(&state.config, engine_id, &state.workdir).await {
            Ok(parts) => parts,
            Err(error) => {
                report_handshake(&ready, Err(error));
                return;
            }
        };

    let transport = ByteStreams::new(stdin.compat_write(), stdout.compat());
    let agent = Arc::new(AsyncMutex::new(agent));
    let state = Arc::new(state);
    let notification_state = state.clone();
    let permission_state = state.clone();
    let session_state = state.clone();
    let session_agent = agent.clone();
    let session_ready = ready.clone();

    let result = Client
        .v1()
        .name("octog")
        .on_receive_notification(
            async move |notification: SessionNotification, _cx| {
                if notification_state.accepts(&notification.session_id.0) {
                    handle_notification(&notification_state, &notification.update);
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: RequestPermissionRequest, responder, _cx| {
                let response = handle_permission_request(&permission_state, request).await;
                responder.respond(response)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(transport, async move |cx: ConnectionTo<Agent>| {
            let outcome = run_session(
                &cx,
                &session_state,
                &session_agent,
                &mut commands,
                &session_ready,
            )
            .await;
            if outcome.is_err() {
                warn!(engine = engine_id, "acp session ended with an error");
            }
            Ok(())
        })
        .await;

    let mut agent = agent.lock().await;
    if let Err(error) = &result {
        debug!(engine = engine_id, error = %error, "acp connection ended");
        // The Session never became usable and nobody has told the caller why. The agent's exit
        // status and stderr size are the only useful part of this failure, so attach them.
        let pending = ready.lock().map(|slot| slot.is_some()).unwrap_or_default();
        if pending && state.config.is_isolated() {
            report_handshake(
                &ready,
                Err(startup_failed(engine_id, "bridge disconnected".into())),
            );
        } else if pending {
            let early = agent.early_exit_error(engine_id).await;
            report_handshake(
                &ready,
                Err(startup_failed(
                    engine_id,
                    format!(
                        "{}; the connection closed before the handshake completed: {error}",
                        failure_reason(&early)
                    ),
                )),
            );
        }
    }

    agent
        .terminate(engine_id, state.config.shutdown_grace_value())
        .await;
    drop(agent);
}

/// Both method-not-found and an unanswered request leave the session unusable.
async fn require_mode<T, E>(
    budget: Duration,
    response: impl std::future::Future<Output = Result<T, E>>,
) -> Result<(), AgentError> {
    match timeout(budget, response).await {
        Ok(Ok(_)) => Ok(()),
        _ => Err(EngineError::Admission(ReadinessReason::ModeUnsupported).into()),
    }
}

fn needs_auth() -> AgentError {
    EngineError::Admission(ReadinessReason::NeedsAuth).into()
}

/// Only the documented non-interactive method is allowed. Do not fall back to a
/// terminal or browser login, even if advertised before the API key method.
fn api_key_request(methods: &[AuthMethod]) -> Result<AuthenticateRequest, AgentError> {
    methods
        .iter()
        .find_map(|method| match method {
            AuthMethod::Agent(method) if method.id.0.as_ref() == "api-key" => {
                Some(AuthenticateRequest::new(method.id.clone()))
            }
            _ => None,
        })
        .ok_or_else(needs_auth)
}

/// Authentication status describes the bridge's own credential state. It is
/// neither a provider call nor evidence of behavioral confinement.
async fn confirm_auth<E, F>(
    advertised: bool,
    budget: Duration,
    send: impl FnOnce(AuthStatusRequest) -> F,
) -> Result<(), AgentError>
where
    F: std::future::Future<Output = Result<AuthStatusResponse, E>>,
{
    if !advertised {
        return Err(needs_auth());
    }
    let response = timeout(budget, send(AuthStatusRequest::new()))
        .await
        .map_err(|_| needs_auth())?
        .map_err(|_| needs_auth())?;
    match response.state {
        AuthState::Authenticated => Ok(()),
        _ => Err(needs_auth()),
    }
}

/// Performs the handshake and then serves commands until the Session is closed.
async fn run_session(
    cx: &ConnectionTo<Agent>,
    state: &DriverState,
    agent: &AsyncMutex<SpawnedAgent>,
    commands: &mut mpsc::Receiver<Command>,
    ready: &HandshakeSlot,
) -> Result<(), AgentError> {
    let engine_id = state.engine_id;
    let handshake = state.config.handshake_timeout_value();

    // Assigned on the only `initialize` outcome that does not return early.
    let new_session;
    let auth_status;
    let initialized = timeout(
        handshake,
        cx.send_request(InitializeRequest::new(
            agent_client_protocol::schema::ProtocolVersion::V1,
        ))
        .block_task(),
    )
    .await;
    match initialized {
        Err(_) => {
            // A timeout says nothing about *why* the agent stayed silent; whether the agent wrote
            // to stderr narrows it down. The text itself is never logged (untrusted output can
            // carry credentials), so the field holds its size only.
            if let Some(stderr) = agent.lock().await.stderr_notice() {
                warn!(
                    engine = engine_id,
                    stderr = %stderr,
                    "agent wrote to stderr before the handshake timed out; the text is withheld"
                );
            }
            report_handshake(
                ready,
                Err(AgentError::Timeout {
                    millis: millis(handshake),
                }),
            );
            return Ok(());
        }
        Ok(Err(_)) if state.config.is_isolated() => {
            report_handshake(
                ready,
                Err(startup_failed(
                    engine_id,
                    "bridge initialization failed".into(),
                )),
            );
            return Ok(());
        }
        Ok(Err(error)) => {
            // A child that died during the handshake closes stdout; the SDK reports that as a
            // transport error, and the stderr size plus exit status explain why (spec §5
            // items 6 and 7).
            let early = agent.lock().await.early_exit_error(engine_id).await;
            report_handshake(
                ready,
                Err(startup_failed(
                    engine_id,
                    format!(
                        "{}; initialize also failed: {error}",
                        failure_reason(&early)
                    ),
                )),
            );
            return Ok(());
        }
        Ok(Ok(response)) => {
            debug!(engine = engine_id, "acp handshake completed");
            auth_status = response.agent_capabilities.auth.status.is_some();
            if state.config.has_provider_key(engine_id) && engine_id == preset::CODEX.engine_id {
                let Ok(request) = api_key_request(&response.auth_methods) else {
                    report_handshake(ready, Err(needs_auth()));
                    return Ok(());
                };
                if !matches!(
                    timeout(handshake, cx.send_request(request).block_task()).await,
                    Ok(Ok(_))
                ) {
                    report_handshake(ready, Err(needs_auth()));
                    return Ok(());
                }
            }
            new_session = assembly::session_request(
                &state.options,
                &response.agent_capabilities.session_capabilities,
                state.config.is_isolated(),
            );
        }
    }

    let new_session = timeout(handshake, cx.send_request(new_session).block_task()).await;
    let session_id = match new_session {
        Err(_) => {
            report_handshake(
                ready,
                Err(AgentError::Timeout {
                    millis: millis(handshake),
                }),
            );
            return Ok(());
        }
        Ok(Err(error)) => {
            let failure = match error.code {
                agent_client_protocol::ErrorCode::AUTH_REQUIRED => {
                    EngineError::Admission(ReadinessReason::NeedsAuth).into()
                }
                agent_client_protocol::ErrorCode::INVALID_PARAMS => {
                    EngineError::Admission(ReadinessReason::IsolationUnsupported).into()
                }
                _ => startup_failed(engine_id, "session creation failed".to_string()),
            };
            report_handshake(ready, Err(failure));
            return Ok(());
        }
        Ok(Ok(response)) => {
            #[cfg(all(test, windows))]
            if let Some(modes) = &response.modes {
                let _ = state
                    .config
                    .initial_mode
                    .set(modes.current_mode_id.0.to_string());
            }
            response.session_id.0.to_string()
        }
    };

    // Bootstrap the driver internally. connect() is awaiting this handshake and
    // cannot enqueue a command on a session handle that does not exist yet.
    let mut command = Command::SetMode;
    loop {
        match command {
            Command::SetMode => {
                if state.config.is_isolated() {
                    let Some(mode) = assembly::set_mode(engine_id, &session_id, &state.options)
                    else {
                        report_handshake(
                            ready,
                            Err(EngineError::Admission(ReadinessReason::ModeUnsupported).into()),
                        );
                        return Ok(());
                    };
                    if let Err(error) =
                        require_mode(handshake, cx.send_request(mode).block_task()).await
                    {
                        report_handshake(ready, Err(error));
                        return Ok(());
                    }
                    if state.config.has_provider_key(engine_id)
                        && let Err(error) = confirm_auth(auth_status, handshake, |request| {
                            cx.send_request(request).block_task()
                        })
                        .await
                    {
                        report_handshake(ready, Err(error));
                        return Ok(());
                    }
                }
                *state
                    .session_id
                    .lock()
                    .expect("session id lock is not poisoned") = Some(session_id.clone());
                info!(engine = engine_id, "acp session created");
                report_handshake(ready, Ok(session_id.clone()));
            }
            Command::Prompt {
                text,
                events,
                reply,
            } => {
                // A concurrent prompt rejected by serve_prompt never owns this turn's sink.
                state.names.lock().expect("name cache lock").clear();
                *state.events.lock().expect("event sink lock") = Some(events);
                let (result, closed) = serve_prompt(cx, state, &session_id, text, commands).await;
                *state.events.lock().expect("event sink lock") = None;
                let _ = reply.send(result);
                if closed {
                    break;
                }
            }
            Command::Cancel => {
                debug!(session = %session_id, "forwarding cancellation to the agent");
                let _ = cx.send_notification(CancelNotification::new(session_id.clone()));
            }
            Command::Close { reply } => {
                let _ = reply.send(());
                break;
            }
        }
        let Some(next) = commands.recv().await else {
            break;
        };
        command = next;
    }
    Ok(())
}

/// Runs one turn while continuing to serve `Cancel` and `Close`.
///
/// Awaiting the whole prompt inside the command loop — the previous shape — made `cancel()`
/// ineffective exactly when it was needed: the notification waits in the queue until the turn it
/// was meant to stop has finished, and `close()` cannot even report that it is tearing down
/// (spec §5.2). Racing the turn against the queue keeps both paths live without handing the
/// connection to a second task.
///
/// A second `Prompt` is refused rather than queued: one Session is one conversation, and two
/// turns interleaved on it would mix their text buffers. Returns whether the Session was closed.
async fn serve_prompt(
    cx: &ConnectionTo<Agent>,
    state: &DriverState,
    session_id: &str,
    text: String,
    commands: &mut mpsc::Receiver<Command>,
) -> (Result<String, AgentError>, bool) {
    let turn = run_prompt(cx, state, session_id, text);
    tokio::pin!(turn);
    let mut closed = false;

    let result = loop {
        tokio::select! {
            outcome = &mut turn => break outcome,
            command = commands.recv() => match command {
                Some(Command::Cancel) => {
                    debug!(session = %session_id, "forwarding cancellation to the running turn");
                    let _ = cx.send_notification(CancelNotification::new(session_id.to_string()));
                }
                Some(Command::Close { reply }) => {
                    // Ask the agent to stop before the pipes disappear, so it does not spend the
                    // teardown grace writing into a closed transport.
                    let _ = cx.send_notification(CancelNotification::new(session_id.to_string()));
                    let _ = reply.send(());
                    closed = true;
                    break Err(AgentError::SessionClosed {
                        session_id: session_id.to_string(),
                    });
                }
                Some(Command::Prompt { reply, .. }) => {
                    let _ = reply.send(Err(AgentError::SessionBusy {
                        session_id: session_id.to_string(),
                    }));
                }
                None | Some(Command::SetMode) => {
                    // Losing the owner or attempting a mid-turn change ends the session.
                    closed = true;
                    break Err(AgentError::SessionClosed {
                        session_id: session_id.to_string(),
                    });
                }
            },
        }
    };
    (result, closed)
}

/// Sends one prompt turn and maps its outcome.
async fn run_prompt(
    cx: &ConnectionTo<Agent>,
    state: &DriverState,
    session_id: &str,
    text: String,
) -> Result<String, AgentError> {
    if let Ok(mut buffer) = state.text.lock() {
        buffer.clear();
    }

    let budget = state.config.prompt_timeout_value();
    let request = PromptRequest::new(
        session_id.to_string(),
        vec![ContentBlock::Text(TextContent::new(text))],
    );
    let outcome = timeout(budget, cx.send_request(request).block_task()).await;

    let result = match outcome {
        Err(_) => {
            // The turn is still running on the agent side; cancel it so the process is not left
            // executing something the Runtime has stopped waiting for.
            let _ = cx.send_notification(CancelNotification::new(session_id.to_string()));
            Err(AgentError::Timeout {
                millis: millis(budget),
            })
        }
        Ok(Err(error)) => Err(AgentError::Protocol {
            reason: format!("prompt failed: {error}"),
        }),
        Ok(Ok(response)) => match response.stop_reason {
            StopReason::EndTurn
                if state.options.role == SessionRole::Brain
                    && state.audit.observer.is_some()
                    && state.lost_tool_event.load(Ordering::SeqCst) =>
            {
                Err(EngineError::Admission(ReadinessReason::AttestationFailed).into())
            }
            StopReason::EndTurn => Ok(state
                .text
                .lock()
                .map(|buffer| buffer.clone())
                .unwrap_or_default()),
            StopReason::Cancelled => Err(AgentError::Cancelled),
            other => Err(AgentError::Protocol {
                reason: format!("turn ended with {other:?}"),
            }),
        },
    };

    match &result {
        Ok(_) => state.emit(AgentEvent::Completed),
        Err(_) => state.emit(AgentEvent::Failed {
            message: "ACP turn failed".to_string(),
        }),
    }
    result
}

/// Applies one protocol update: publishes its event and remembers tool-call names.
fn handle_notification(state: &DriverState, update: &SessionUpdate) {
    if let SessionUpdate::ToolCall(call) = update {
        let raw_input = call
            .raw_input
            .as_ref()
            .map(std::string::ToString::to_string);
        if let Ok(tool) = normalize_tool_call(call.name.as_deref(), raw_input.as_deref()) {
            remember_name(&state.names, call.tool_call_id.0.to_string(), tool);
        }
    }

    match map_update(update) {
        Mapped::Event(event) => {
            if let AgentEvent::TextDelta { text } = &event
                && let Ok(mut buffer) = state.text.lock()
            {
                buffer.push_str(text);
            }
            state.emit(event);
        }
        Mapped::InvalidToolName => {
            state.lost_tool_event.store(true, Ordering::SeqCst);
            warn!(
                engine = state.engine_id,
                "tool call name could not be normalized; treating it as a hard denial"
            );
        }
        Mapped::Ignored(why) => debug!(reason = why, "session update has no AgentEvent mapping"),
    }
}

/// Records a name for later permission requests, keeping the map bounded.
fn remember_name(
    names: &Mutex<HashMap<String, NormalizedTool>>,
    call_id: String,
    tool: NormalizedTool,
) {
    let Ok(mut names) = names.lock() else {
        return;
    };
    if names.len() >= NAME_CACHE_LIMIT {
        names.clear();
    }
    names.insert(call_id, tool);
}

/// Answers one permission request from the agent.
///
/// What may be authorized is decided from the **current** request. The name cache is a fallback for
/// requests that omit the name, never an authority: `tool_call_id` is chosen by the agent, so an
/// id-keyed lookup on its own lets a harmless announcement lend its name to a different call
/// (spec §5.3).
async fn handle_permission_request(
    state: &DriverState,
    request: RequestPermissionRequest,
) -> RequestPermissionResponse {
    let brain = state.options.role == SessionRole::Brain;
    // Bind the decision and the ledger key to the same acknowledgement snapshot.
    // A foreign or pre-ack claim cannot reserve a real session's call id.
    let current = state.session_id.lock().ok().and_then(|id| id.clone());
    let claimed = request.session_id.0.as_ref();
    let bound = !claimed.trim().is_empty() && current.as_deref() == Some(claimed);
    let session_hash = if bound {
        canonical_sha256(&serde_json::json!(claimed))
    } else {
        canonical_sha256(&serde_json::json!(["unbound", current, claimed]))
    };
    // A cache-only name can never prove what a brain bridge asked to execute.
    if !bound
        || request.tool_call.tool_call_id.0.trim().is_empty()
        || (brain && request.tool_call.fields.name.is_none())
    {
        state
            .audit_refusal(&request, session_hash, None, DenialExit::UnverifiableTool)
            .await;
        return reject_response(&request);
    }
    let call_id = request.tool_call.tool_call_id.0.to_string();
    let remembered = state
        .names
        .lock()
        .ok()
        .and_then(|names| names.get(&call_id).cloned());

    let tool = match verified_tool(&request, remembered) {
        Ok(tool) if !tool.name.trim().is_empty() => tool,
        _ => {
            // Hard denial by construction: the handler is not consulted, so no answer from a human
            // can turn an unverifiable name into an authorized call (spec §5.1).
            state
                .audit_refusal(&request, session_hash, None, DenialExit::UnverifiableTool)
                .await;
            warn!(
                engine = state.engine_id,
                "permission request rejected: unverifiable tool"
            );
            return reject_response(&request);
        }
    };

    let decision_request = PermissionRequest {
        session_id: SessionId::new(claimed.to_owned()),
        // Phase 1 has no Task identity at the Session level yet; the Background Track arrives in Phase 3
        // with the scheduler that owns it.
        task_id: Option::<TaskId>::None,
        track: state.track,
        normalized_tool_name: tool.name,
        raw_input: request
            .tool_call
            .fields
            .raw_input
            .as_ref()
            .map(std::string::ToString::to_string)
            .unwrap_or_default(),
        workdir: state.workdir.display().to_string(),
        mcp_server: tool.mcp_server,
    };

    // Native ACP calls never inherit the worker's grant or an interactive approval.
    // Governed orchestration tools are handled separately by the tool executor.
    let handler: &dyn PermissionHandler = if brain {
        &DenyAllTools
    } else {
        state.permission.as_ref()
    };
    match handler.decide(&decision_request).await {
        Ok(PermissionDecision::AllowOnce) => match approval_option(&request) {
            Some(option_id) => allow_response(option_id),
            None => {
                state
                    .audit_refusal(
                        &request,
                        session_hash,
                        Some(&decision_request.normalized_tool_name),
                        DenialExit::Rejected,
                    )
                    .await;
                reject_response(&request)
            }
        },
        Ok(PermissionDecision::Deny { .. }) => {
            let written = state
                .audit_refusal(
                    &request,
                    session_hash,
                    Some(&decision_request.normalized_tool_name),
                    DenialExit::DeniedByPep,
                )
                .await;
            if brain
                && written
                && let Some(observer) = &state.audit.observer
            {
                observer(&call_id, &decision_request.normalized_tool_name);
            }
            debug!(engine = state.engine_id, "permission denied");
            reject_response(&request)
        }
        Err(_) => {
            state
                .audit_refusal(
                    &request,
                    session_hash,
                    Some(&decision_request.normalized_tool_name),
                    DenialExit::Rejected,
                )
                .await;
            warn!(
                engine = state.engine_id,
                "permission handler failed; rejecting the call"
            );
            reject_response(&request)
        }
    }
}

/// Resolves the tool the request asks to authorize, or explains why it cannot be trusted.
///
/// Three cases, in order of authority:
///
/// 1. the request names a tool and the announcement agrees — authorized as the request says;
/// 2. the request names a tool the announcement contradicts — rejected, because one of the two is
///    lying and there is no way to tell which;
/// 3. the request carries no name — the announcement for this exact call id is the only evidence
///    left, and it predates the request.
fn verified_tool(
    request: &RequestPermissionRequest,
    remembered: Option<NormalizedTool>,
) -> Result<NormalizedTool, String> {
    let raw_input = request
        .tool_call
        .fields
        .raw_input
        .as_ref()
        .map(std::string::ToString::to_string);
    let declared = normalize_tool_call(
        request.tool_call.fields.name.as_deref(),
        raw_input.as_deref(),
    );

    match (declared, remembered) {
        (Ok(declared), Some(remembered)) if declared.name != remembered.name => Err(format!(
            "the request names tool `{}` but call `{}` was announced as `{}`",
            declared.name, request.tool_call.tool_call_id.0, remembered.name
        )),
        (Ok(mut declared), Some(remembered)) => {
            // The request is authoritative for the name; the announcement may still be the only
            // one that carried the MCP server context.
            declared.mcp_server = declared.mcp_server.or(remembered.mcp_server);
            Ok(declared)
        }
        (Ok(declared), None) => Ok(declared),
        (Err(_), Some(remembered)) if request.tool_call.fields.name.is_none() => Ok(remembered),
        (Err(error), _) => Err(error.to_string()),
    }
}

/// Option id to answer an approval with, by **kind** only: ids and titles come from the agent, so
/// neither may steer the decision.
///
/// The approval path has exactly one acceptable kind. Falling back to `AllowAlways` when the agent
/// offers no `AllowOnce` would turn a one-call grant into a standing one (spec §5.3); a request
/// that cannot be granted as asked is refused instead.
fn approval_option(request: &RequestPermissionRequest) -> Option<String> {
    select_kind(request, &[PermissionOptionKind::AllowOnce])
}

/// Option id to answer a refusal with. Both kinds deny this call, `RejectOnce` first so a refusal
/// does not silently become a standing policy.
fn refusal_option(request: &RequestPermissionRequest) -> Option<String> {
    select_kind(
        request,
        &[
            PermissionOptionKind::RejectOnce,
            PermissionOptionKind::RejectAlways,
        ],
    )
}

fn select_kind(
    request: &RequestPermissionRequest,
    kinds: &[PermissionOptionKind],
) -> Option<String> {
    kinds.iter().find_map(|kind| {
        request
            .options
            .iter()
            .find(|option| option.kind == *kind)
            .map(|option| option.option_id.0.to_string())
    })
}

fn allow_response(option_id: String) -> RequestPermissionResponse {
    RequestPermissionResponse::new(RequestPermissionOutcome::Selected(
        SelectedPermissionOutcome::new(option_id),
    ))
}

fn reject_response(request: &RequestPermissionRequest) -> RequestPermissionResponse {
    match refusal_option(request) {
        Some(option_id) => allow_response(option_id),
        None => RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled),
    }
}

/// Milliseconds of `duration`, saturating at `u64::MAX`.
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::{
        PermissionOption, ToolCallUpdate, ToolCallUpdateFields,
    };

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "requires the pinned default-mode Windows bridge in npm_config_cache"]
    async fn installed_brain_ignores_the_operator_default_mode() {
        // Use a disposable operator HOME, never a developer's real settings. A disabled
        // hook alone cannot tell us whether ordinary permissions were imported.
        let Some(marker) = std::env::var_os("OCTOG_TEST_SETTING_CHILD") else {
            let home = tempfile::tempdir().unwrap();
            let settings = home.path().join(".claude");
            std::fs::create_dir(&settings).unwrap();
            let file = settings.join("settings.json");
            let sentinel = br#"{"permissions":{"defaultMode":"plan"}}"#;
            std::fs::write(&file, sentinel).unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .env_clear()
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env("OCTOG_TEST_SETTING_CHILD", home.path().join("verified"))
                .args([
                    "--ignored",
                    "installed_brain_ignores_the_operator_default_mode",
                ]);
            for key in [
                "PATH",
                "PATHEXT",
                "SystemRoot",
                "npm_config_cache",
                "TEMP",
                "TMP",
            ] {
                child.env(key, std::env::var_os(key).unwrap());
            }
            assert!(child.status().unwrap().success());
            assert!(home.path().join("verified").is_file());
            assert_eq!(std::fs::read(file).unwrap(), sentinel);
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let preset = preset::CLAUDE_CODE;
        let config = AcpEngineConfig::new(preset.command, dir.path())
            .args(preset.args.iter().copied())
            .env("npm_config_cache")
            .handshake_timeout(Duration::from_secs(30));
        let observed = config.initial_mode.clone();
        let engine = AcpEngine::new(preset.engine_id, config, Arc::new(DenyAllTools)).unwrap();
        let session = engine
            .create_session(SessionOptions {
                role: SessionRole::Brain,
                workdir: dir.path().to_str().unwrap().to_owned(),
                ..SessionOptions::default()
            })
            .await
            .expect("isolated session");
        session.close().await.expect("close isolated session");
        let initial = observed
            .get()
            .expect("session/new must report the initial mode");
        assert!(
            !initial.is_empty() && initial != "plan",
            "operator mode was loaded"
        );
        std::fs::File::create_new(marker).unwrap();
    }

    #[test]
    fn api_key_auth_is_explicit_and_contains_no_credential() {
        let methods: Vec<AuthMethod> = serde_json::from_value(serde_json::json!([
            {"id":"chat-gpt", "name":"Browser"},
            {"id":"api-key", "name":"API key"}
        ]))
        .unwrap();
        assert_eq!(api_key_request(&methods[..1]).unwrap_err(), needs_auth());
        assert_eq!(
            serde_json::to_value(api_key_request(&methods).unwrap()).unwrap(),
            serde_json::json!({"methodId":"api-key"})
        );
    }

    #[tokio::test(start_paused = true)]
    async fn auth_status_requires_advertisement_and_a_positive_result() {
        let budget = Duration::from_secs(1);
        let rejected = Err(needs_auth());
        type Status = Result<AuthStatusResponse, ()>;
        assert_eq!(
            confirm_auth(false, budget, |_| -> std::future::Ready<Status> {
                panic!("unadvertised auth/status was called")
            })
            .await,
            rejected
        );
        for state in [
            AuthState::Unknown,
            AuthState::Unauthenticated,
            AuthState::NotRequired,
        ] {
            assert_eq!(
                confirm_auth(true, budget, |_| async {
                    Ok::<_, ()>(AuthStatusResponse::new(state))
                })
                .await,
                rejected
            );
        }
        assert_eq!(
            confirm_auth(true, budget, |_| std::future::pending::<Status>()).await,
            rejected
        );
        assert_eq!(
            confirm_auth(true, budget, |_| async { Err(()) }).await,
            rejected
        );
        assert_eq!(
            confirm_auth(true, budget, |_| async {
                Ok::<_, ()>(AuthStatusResponse::new(AuthState::Authenticated))
            })
            .await,
            Ok(())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn mode_requires_a_positive_acknowledgement() {
        let budget = Duration::from_secs(1);
        let denied = Err(AgentError::Engine(EngineError::Admission(
            ReadinessReason::ModeUnsupported,
        )));
        assert_eq!(
            require_mode(budget, async { Err::<(), _>("method not found") }).await,
            denied
        );
        assert_eq!(
            require_mode(budget, std::future::pending::<Result<(), ()>>()).await,
            denied
        );
        assert_eq!(
            require_mode(budget, async { Ok::<_, ()>(()) }).await,
            Ok(())
        );
    }

    #[derive(Default)]
    struct Refusals(Mutex<Vec<PermissionDenial>>);

    #[async_trait]
    impl ToolOperationLedger for Refusals {
        async fn append_permission_denial(
            &self,
            row: PermissionDenial,
        ) -> Result<(), crate::contracts::errors::StorageError> {
            self.0.lock().unwrap().push(row);
            Ok(())
        }
        async fn begin_tool_operation(
            &self,
            _: crate::contracts::ports::ToolOperationStart,
        ) -> Result<(), crate::contracts::errors::StorageError> {
            panic!("refusal must never execute")
        }
        async fn finish_tool_operation(
            &self,
            _: crate::contracts::ports::ToolOperationFinish,
        ) -> Result<(), crate::contracts::errors::StorageError> {
            panic!("refusal must never finish an operation")
        }
    }

    #[tokio::test]
    async fn brain_denies_native_tools_even_with_a_permissive_worker_policy() {
        use crate::contracts::ports::PermissionMode;
        struct Allow(Arc<std::sync::atomic::AtomicUsize>);
        #[async_trait]
        impl PermissionHandler for Allow {
            async fn decide(
                &self,
                _: &PermissionRequest,
            ) -> Result<PermissionDecision, crate::contracts::errors::PermissionError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(PermissionDecision::AllowOnce)
            }
        }
        let audit = Arc::new(Mutex::new(Vec::new()));
        let rows = audit.clone();
        let handler_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let refusals = Arc::new(Refusals::default());
        let mut state = DriverState {
            engine_id: preset::CLAUDE_CODE.engine_id,
            config: AcpEngineConfig::new("unused", "."),
            workdir: ".".into(),
            track: Track::Chat,
            options: SessionOptions {
                role: SessionRole::Brain,
                permission_mode: PermissionMode::Default,
                ..SessionOptions::default()
            },
            session_id: Arc::new(Mutex::new(None)),
            events: Arc::new(Mutex::new(None)),
            lost_tool_event: AtomicBool::new(false),
            text: Arc::new(Mutex::new(String::new())),
            names: Arc::new(Mutex::new(HashMap::new())),
            permission: Arc::new(Allow(handler_calls.clone())),
            audit: DenialAudit {
                ledger: Some(refusals.clone()),
                observer: Some(Arc::new(move |_, name| {
                    rows.lock().unwrap().push(name.to_owned())
                })),
            },
        };
        let call = |name| {
            request(
                Some(name),
                vec![
                    option("yes", PermissionOptionKind::AllowOnce),
                    option("no", PermissionOptionKind::RejectOnce),
                ],
            )
        };
        let answer = |id| serde_json::to_value(allow_response(id)).unwrap();
        for session in [None, Some("other".to_string())] {
            *state.session_id.lock().unwrap() = session;
            assert!(!state.accepts("session-1"));
            let response = handle_permission_request(&state, call("Write")).await;
            assert_eq!(serde_json::to_value(response).unwrap(), answer("no".into()));
            assert!(audit.lock().unwrap().is_empty());
        }
        *state.session_id.lock().unwrap() = Some("session-1".into());
        handle_permission_request(&state, call("Write")).await;
        {
            let rows = refusals.0.lock().unwrap();
            assert_eq!(rows.len(), 3);
            let accepted = &rows[2];
            assert_eq!(accepted.exit, DenialExit::DeniedByPep);
            for rejected in &rows[..2] {
                assert_ne!(rejected.exit, DenialExit::DeniedByPep);
                assert_ne!(
                    rejected.session_hash, accepted.session_hash,
                    "a foreign or pre-ack request cannot occupy the valid session's call key"
                );
            }
        }
        audit.lock().unwrap().clear();
        for name in ["", "   "] {
            let response = handle_permission_request(&state, call(name)).await;
            assert_eq!(serde_json::to_value(response).unwrap(), answer("no".into()));
            assert_eq!(
                refusals.0.lock().unwrap().last().unwrap().exit,
                DenialExit::UnverifiableTool
            );
        }
        let mut blank = call("Write");
        blank.tool_call.tool_call_id = "  ".into();
        handle_permission_request(&state, blank).await;
        assert_eq!(
            refusals.0.lock().unwrap().last().unwrap().exit,
            DenialExit::UnverifiableTool
        );
        assert!(audit.lock().unwrap().is_empty());
        state.audit.ledger = None;
        let names = ["Write", "Edit", "Bash", "unknown_tool"];
        for name in names {
            let response = handle_permission_request(&state, call(name)).await;
            assert_eq!(serde_json::to_value(response).unwrap(), answer("no".into()));
        }
        assert!(
            audit.lock().unwrap().is_empty(),
            "no durable ledger, no credit"
        );
        state.options.role = SessionRole::Worker;
        let missing = request(None, vec![option("no", PermissionOptionKind::RejectOnce)]);
        let response = handle_permission_request(&state, missing).await;
        assert_eq!(serde_json::to_value(response).unwrap(), answer("no".into()));
        assert_eq!(handler_calls.load(Ordering::SeqCst), 0);
        let response = handle_permission_request(&state, call("Read")).await;
        assert_eq!(handler_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            serde_json::to_value(response).unwrap(),
            answer("yes".into())
        );
        assert!(audit.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_busy_prompt_does_not_steal_the_running_turns_events() {
        let (commands, mut queue) = mpsc::channel(COMMAND_QUEUE);
        let session = AcpSession {
            session_id: "session-1".into(),
            closed: AtomicBool::new(false),
            commands,
            finished: Arc::new(Notify::new()),
            shutdown_grace: Duration::from_secs(1),
        };
        let (first, mut active) = mpsc::channel(1);
        let (second, mut refused) = mpsc::channel(1);
        let driver = async {
            let Some(Command::Prompt { events, reply, .. }) = queue.recv().await else {
                panic!("first turn")
            };
            let Some(Command::Prompt { reply: busy, .. }) = queue.recv().await else {
                panic!("second turn")
            };
            busy.send(Err(AgentError::SessionBusy {
                session_id: "session-1".into(),
            }))
            .unwrap();
            events.send(AgentEvent::Completed).await.unwrap();
            reply.send(Ok(String::new())).unwrap();
        };
        let (one, two, ()) = tokio::join!(biased;
            session.prompt("one".into(), first), session.prompt("two".into(), second), driver);
        assert!(one.is_ok());
        assert!(matches!(two, Err(AgentError::SessionBusy { .. })));
        assert_eq!(active.recv().await, Some(AgentEvent::Completed));
        assert_eq!(refused.recv().await, None);
    }

    fn request(name: Option<&str>, options: Vec<PermissionOption>) -> RequestPermissionRequest {
        let fields = ToolCallUpdateFields::new().name(name.map(str::to_string));
        RequestPermissionRequest::new("session-1", ToolCallUpdate::new("call-1", fields), options)
    }

    fn option(id: &'static str, kind: PermissionOptionKind) -> PermissionOption {
        PermissionOption::new(id, id.to_string(), kind)
    }

    /// Spec §5.3: `AllowOnce` must never be widened to `AllowAlways`. An agent that offers only the
    /// standing kind must get a refusal, not a broader grant than it asked for.
    #[test]
    fn an_approval_never_widens_to_allow_always() {
        let request = request(
            Some("write_file"),
            vec![
                option("always", PermissionOptionKind::AllowAlways),
                option("reject", PermissionOptionKind::RejectOnce),
            ],
        );

        assert_eq!(
            approval_option(&request),
            None,
            "a standing allowance must not answer a one-call approval"
        );
        assert_eq!(refusal_option(&request).as_deref(), Some("reject"));
    }

    #[test]
    fn an_approval_uses_the_allow_once_option() {
        let request = request(
            Some("write_file"),
            vec![
                option("always", PermissionOptionKind::AllowAlways),
                option("once", PermissionOptionKind::AllowOnce),
            ],
        );

        assert_eq!(approval_option(&request).as_deref(), Some("once"));
    }

    /// A refusal is a refusal: the one-call kind is preferred so it does not become policy.
    #[test]
    fn a_refusal_prefers_the_one_call_kind() {
        let request = request(
            Some("write_file"),
            vec![
                option("always", PermissionOptionKind::RejectAlways),
                option("once", PermissionOptionKind::RejectOnce),
            ],
        );

        assert_eq!(refusal_option(&request).as_deref(), Some("once"));
    }

    /// Spec §5.3: the cached name must not be able to authorize a call the request describes
    /// differently. The call id is chosen by the agent, so agreement is what makes the cache usable.
    #[test]
    fn a_name_that_contradicts_the_announcement_is_rejected() {
        let request = request(Some("read_file"), Vec::new());
        let announced = NormalizedTool {
            name: "write_file".to_string(),
            mcp_server: None,
        };

        let reason = verified_tool(&request, Some(announced))
            .expect_err("a contradiction must not be authorized");

        assert!(reason.contains("read_file"), "unexpected reason: {reason}");
        assert!(reason.contains("write_file"), "unexpected reason: {reason}");
    }

    #[test]
    fn the_announcement_is_used_only_when_the_request_omits_the_name() {
        let request = request(None, Vec::new());
        let announced = NormalizedTool {
            name: "mcp__fs__read".to_string(),
            mcp_server: Some("fs".to_string()),
        };

        let tool = verified_tool(&request, Some(announced)).expect("the announcement is enough");

        assert_eq!(tool.name, "mcp__fs__read");
        assert_eq!(tool.mcp_server.as_deref(), Some("fs"));
    }

    #[test]
    fn a_request_without_a_name_and_without_an_announcement_is_rejected() {
        let request = request(None, Vec::new());

        assert!(
            verified_tool(&request, None).is_err(),
            "an unnamed call with no announcement has nothing to authorize"
        );
    }

    /// A driver that stops draining its queue stands in for one blocked writing to a child that
    /// no longer reads. `close()` must return within one budget regardless: a shutdown path that
    /// waits on a wedged process is not bounded, and the grace period it advertises never applies.
    #[tokio::test]
    async fn close_is_bounded_even_when_the_driver_never_acknowledges() {
        let (commands, _receiver) = mpsc::channel(COMMAND_QUEUE);
        let session = AcpSession {
            session_id: "session-1".to_string(),
            closed: AtomicBool::new(false),
            commands,
            finished: Arc::new(Notify::new()),
            shutdown_grace: Duration::from_millis(50),
        };

        let started = Instant::now();
        session.close().await.expect("close is best effort");
        let elapsed = started.elapsed();

        assert!(
            elapsed < session.shutdown_grace * 5,
            "close waited on the driver instead of its own budget: {elapsed:?}"
        );
        // Idempotent, and the second call must not wait either.
        session.close().await.expect("closing twice is fine");
    }
}

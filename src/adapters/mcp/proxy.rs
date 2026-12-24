// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! MCP stdio proxy used as the upstream of the ledger-bound tool executor.
//!
//! The proxy is the only place that starts an MCP server process and sends `tools/call` to it.
//! It speaks the official RMCP client over a child process whose environment is cleared and
//! rebuilt from an explicit allowlist. Cancellation turns into a `notifications/cancelled`
//! request; the abort is reported as confirmed only when the server terminates the request
//! (a response or transport close observed within the confirmation window). Otherwise the proxy
//! returns [`ToolError::CancellationUnconfirmed`] so the ledger-bound executor leaves the
//! operation `Executing` for restart reconciliation.

use std::collections::BTreeMap;
use std::future::Future;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CancelledNotificationParam, ClientConfig,
    ClientRequest, JsonRpcMessage, ServerResult,
};
use rmcp::serve_client;
use rmcp::service::{
    PeerRequestOptions, RoleClient, RunningService, RxJsonRpcMessage, TxJsonRpcMessage,
};
use rmcp::transport::Transport;
use rmcp::transport::async_rw::AsyncRwTransport;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::contracts::errors::ToolError;
use crate::contracts::ports::{ToolCallOutcome, ToolCallRequest, ToolExecutor};
use crate::kernel::policy_scope::current_tool_scope;

/// Environment variables passed to a spawned MCP server (plus explicitly configured ones).
const HOST_ENV_ALLOWLIST: &[&str] = &["PATH", "LANG", "LC_ALL", "TERM"];

/// Additional variables a Windows Node.js child needs to start.
#[cfg(windows)]
const WINDOWS_ENV_ALLOWLIST: &[&str] = &[
    "SYSTEMROOT",
    "PATHEXT",
    "COMSPEC",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
];

/// How long the RMCP handshake may take before the child is considered unusable.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Default window in which an aborted call must prove it stopped.
const DEFAULT_ABORT_CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(5);

/// Launch configuration of one stdio MCP server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerSpec {
    /// Server name used in normalized `mcp__<server>__<tool>` names.
    pub name: String,
    /// Executable to spawn.
    pub command: String,
    /// Arguments passed to the executable.
    pub args: Vec<String>,
    /// Explicit environment entries; everything else was cleared except the host allowlist.
    pub env: BTreeMap<String, String>,
}

impl McpServerSpec {
    /// Creates a server spec with no arguments or extra environment.
    pub fn new(name: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            command: command.into(),
            args: Vec::new(),
            env: BTreeMap::new(),
        }
    }

    /// Appends one argument.
    pub fn arg(mut self, argument: impl Into<String>) -> Self {
        self.args.push(argument.into());
        self
    }

    /// Appends several arguments.
    pub fn args<I, S>(mut self, arguments: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(arguments.into_iter().map(Into::into));
        self
    }

    /// Adds one explicit environment entry.
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(name.into(), value.into());
        self
    }
}

struct ProxyInner {
    servers: BTreeMap<String, McpServerSpec>,
    abort_confirmation_timeout: Duration,
}

/// MCP server proxy implementing [`ToolExecutor`].
///
/// It only performs the upstream call; the governed order (authorization → `Executing` →
/// upstream → terminal write-back) is enforced by
/// [`crate::runtime::tool_ledger::LedgerBoundToolExecutor`], which wraps this executor in the
/// production wiring.
#[derive(Clone)]
pub struct McpToolProxy {
    inner: std::sync::Arc<ProxyInner>,
}

impl std::fmt::Debug for McpToolProxy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpToolProxy")
            .field("servers", &self.inner.servers.keys().collect::<Vec<_>>())
            .field(
                "abort_confirmation_timeout",
                &self.inner.abort_confirmation_timeout,
            )
            .finish()
    }
}

impl McpToolProxy {
    /// Builds a proxy over the configured servers.
    pub fn new(servers: Vec<McpServerSpec>) -> Self {
        let servers = servers
            .into_iter()
            .map(|spec| (spec.name.clone(), spec))
            .collect();
        Self {
            inner: std::sync::Arc::new(ProxyInner {
                servers,
                abort_confirmation_timeout: DEFAULT_ABORT_CONFIRMATION_TIMEOUT,
            }),
        }
    }

    /// Overrides the window in which an aborted call must prove it stopped.
    pub fn with_abort_confirmation_timeout(mut self, timeout: Duration) -> Self {
        let mut inner = (*self.inner).clone_for_override();
        inner.abort_confirmation_timeout = timeout;
        self.inner = std::sync::Arc::new(inner);
        self
    }

    /// Parses `mcp__<server>__<tool>` into its two components.
    fn split_tool_name(normalized_name: &str) -> Option<(&str, &str)> {
        let rest = normalized_name.strip_prefix("mcp__")?;
        let (server, tool) = rest.split_once("__")?;
        if server.is_empty() || tool.is_empty() {
            return None;
        }
        Some((server, tool))
    }

    fn build_command(spec: &McpServerSpec) -> Command {
        let mut command = Command::new(&spec.command);
        command.args(&spec.args);
        command.env_clear();
        for key in HOST_ENV_ALLOWLIST {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        #[cfg(windows)]
        for key in WINDOWS_ENV_ALLOWLIST {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        for (key, value) in &spec.env {
            command.env(key, value);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        command
    }

    async fn call_upstream(
        &self,
        spec: &McpServerSpec,
        tool: &str,
        arguments: serde_json::Map<String, serde_json::Value>,
        cancellation: CancellationToken,
        request_tool: &str,
    ) -> Result<ToolCallOutcome, ToolError> {
        if cancellation.is_cancelled() {
            return Err(ToolError::Cancelled {
                tool: request_tool.to_string(),
                reason: "cancelled before the MCP server was spawned".to_string(),
            });
        }
        let mut command = Self::build_command(spec);
        let mut child = command.spawn().map_err(|error| ToolError::Failed {
            tool: request_tool.to_string(),
            reason: format!("failed to spawn MCP server `{}`: {error}", spec.name),
        })?;
        let stdin = child.stdin.take().ok_or_else(|| ToolError::Failed {
            tool: request_tool.to_string(),
            reason: format!("MCP server `{}` stdin was not captured", spec.name),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| ToolError::Failed {
            tool: request_tool.to_string(),
            reason: format!("MCP server `{}` stdout was not captured", spec.name),
        })?;

        let observer = Arc::new(TerminationObserver::new());
        let transport = ObservingTransport {
            inner: AsyncRwTransport::new(stdout, stdin),
            observer: Arc::clone(&observer),
        };
        let client = match tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            serve_client(ClientConfig::default(), transport),
        )
        .await
        {
            Ok(Ok(client)) => client,
            Err(_) if cancellation.is_cancelled() => {
                stop_session_after_failed_handshake(child).await;
                return Err(ToolError::Cancelled {
                    tool: request_tool.to_string(),
                    reason: "cancelled during the MCP handshake".to_string(),
                });
            }
            Ok(Err(error)) => {
                stop_session_after_failed_handshake(child).await;
                return Err(ToolError::Failed {
                    tool: request_tool.to_string(),
                    reason: format!("MCP server `{}` handshake failed: {error}", spec.name),
                });
            }
            Err(_) => {
                stop_session_after_failed_handshake(child).await;
                return Err(ToolError::Failed {
                    tool: request_tool.to_string(),
                    reason: format!("MCP server `{}` handshake timed out", spec.name),
                });
            }
        };

        let mut params = CallToolRequestParams::new(tool.to_string());
        params.arguments = Some(arguments);
        let request = ClientRequest::CallToolRequest(CallToolRequest::new(params));
        let handle = match client
            .peer()
            .send_request_with_option(request, PeerRequestOptions::default())
            .await
        {
            Ok(handle) => handle,
            Err(error) => {
                stop_session(client, child).await;
                return Err(ToolError::Failed {
                    tool: request_tool.to_string(),
                    reason: format!("MCP call could not be sent: {error}"),
                });
            }
        };
        let request_id = handle.id.clone();
        let response = handle.await_response();
        tokio::pin!(response);

        let waited = match await_response_or_cancel(&mut response, &cancellation).await {
            WaitOutcome::Normal(result) => Waited::Normal(Box::new(result)),
            WaitOutcome::Cancelled => Waited::Cancelled,
        };

        match waited {
            Waited::Cancelled => {
                let seen = observer.count();
                let notify_result = client
                    .peer()
                    .notify_cancelled(CancelledNotificationParam::new(
                        Some(request_id),
                        Some("cancelled by caller".to_string()),
                    ))
                    .await;
                let confirmed = if notify_result.is_err() {
                    // The transport is already closed: the upstream call cannot continue.
                    true
                } else {
                    // RMCP locally cancels its own pending handle as soon as the notification is
                    // written, so that handle cannot prove the server stopped. Confirmation comes
                    // from an actual inbound termination observed on the transport: a response
                    // (including an error response) for the call, or a transport close.
                    tokio::time::timeout(
                        self.inner.abort_confirmation_timeout,
                        observer.wait_past(seen),
                    )
                    .await
                    .is_ok()
                };
                if confirmed {
                    stop_session(client, child).await;
                    Err(ToolError::Cancelled {
                        tool: request_tool.to_string(),
                        reason: "cancelled by caller".to_string(),
                    })
                } else {
                    // The stop was not proven within the confirmation window. Do not release the
                    // upstream resources: keep the session and child alive so a late stop cannot
                    // be mistaken for a clean termination. Restart reconciliation turns the
                    // operation row from `Executing` into `Unknown`.
                    detach_unconfirmed_session(client, child);
                    Err(ToolError::CancellationUnconfirmed {
                        tool: request_tool.to_string(),
                    })
                }
            }
            Waited::Normal(result) => {
                let outcome = match *result {
                    Ok(ServerResult::CallToolResult(result)) => {
                        let ok = !result.is_error.unwrap_or(false);
                        let output_json = serde_json::to_string(&result).unwrap_or_else(|_| {
                            "{\"error\":\"unserializable tool result\"}".to_string()
                        });
                        Ok(ToolCallOutcome { ok, output_json })
                    }
                    Ok(_) => Err(ToolError::Failed {
                        tool: request_tool.to_string(),
                        reason: "MCP server returned an unexpected result type".to_string(),
                    }),
                    Err(error) => Err(ToolError::Failed {
                        tool: request_tool.to_string(),
                        reason: format!("MCP call failed: {error}"),
                    }),
                };
                stop_session(client, child).await;
                outcome
            }
        }
    }
}

enum Waited {
    Normal(Box<Result<ServerResult, rmcp::ServiceError>>),
    Cancelled,
}

enum WaitOutcome<T> {
    Normal(T),
    Cancelled,
}

/// Waits for either the upstream response or caller cancellation.
///
/// A response that is already ready wins over a simultaneously ready cancellation token, and a
/// cancellation that is observed first still re-polls the response once so a response that became
/// ready in the same poll cycle is treated as a normal completion instead of an unconfirmed
/// cancellation.
async fn await_response_or_cancel<F: Future + Unpin>(
    response: &mut F,
    cancellation: &CancellationToken,
) -> WaitOutcome<F::Output> {
    let mut outcome = tokio::select! {
        biased;
        result = &mut *response => WaitOutcome::Normal(result),
        () = cancellation.cancelled() => WaitOutcome::Cancelled,
    };
    if matches!(outcome, WaitOutcome::Cancelled)
        && let Some(result) = poll_once(response).await
    {
        outcome = WaitOutcome::Normal(result);
    }
    outcome
}

/// Polls a future exactly once without waking it, returning `Some` when it is already complete.
async fn poll_once<F: Future + Unpin>(future: &mut F) -> Option<F::Output> {
    std::future::poll_fn(
        |context| match std::pin::Pin::new(&mut *future).poll(context) {
            std::task::Poll::Ready(output) => std::task::Poll::Ready(Some(output)),
            std::task::Poll::Pending => std::task::Poll::Ready(None),
        },
    )
    .await
}

/// Observes when the upstream terminates the in-flight request: a response, an error response,
/// or a transport close.
///
/// RMCP cancels its own pending request handle locally when a cancellation notification is
/// written, dropping the server's later reply. This transport wrapper sees the inbound frames
/// before RMCP routes them so confirmation reflects what the server actually did.
struct TerminationObserver {
    counter: watch::Sender<u64>,
}

impl TerminationObserver {
    fn new() -> Self {
        let (counter, _) = watch::channel(0_u64);
        Self { counter }
    }

    fn count(&self) -> u64 {
        *self.counter.borrow()
    }

    fn mark_terminated(&self) {
        self.counter
            .send_modify(|count| *count = count.wrapping_add(1));
    }

    async fn wait_past(&self, seen: u64) {
        let mut receiver = self.counter.subscribe();
        loop {
            if *receiver.borrow_and_update() != seen {
                return;
            }
            if receiver.changed().await.is_err() {
                return;
            }
        }
    }
}

struct ObservingTransport {
    inner: AsyncRwTransport<RoleClient, ChildStdout, ChildStdin>,
    observer: Arc<TerminationObserver>,
}

impl Transport<RoleClient> for ObservingTransport {
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.inner.send(item)
    }

    fn receive(&mut self) -> impl Future<Output = Option<RxJsonRpcMessage<RoleClient>>> + Send {
        let observer = Arc::clone(&self.observer);
        let inner = &mut self.inner;
        async move {
            let message = inner.receive().await;
            match &message {
                Some(JsonRpcMessage::Response(_)) | Some(JsonRpcMessage::Error(_)) | None => {
                    observer.mark_terminated()
                }
                Some(JsonRpcMessage::Request(_)) | Some(JsonRpcMessage::Notification(_)) => {}
            }
            message
        }
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }
}

impl ProxyInner {
    fn clone_for_override(&self) -> ProxyInner {
        ProxyInner {
            servers: self.servers.clone(),
            abort_confirmation_timeout: self.abort_confirmation_timeout,
        }
    }
}

impl Clone for ProxyInner {
    fn clone(&self) -> Self {
        self.clone_for_override()
    }
}

fn detach_unconfirmed_session(client: RunningService<RoleClient, ClientConfig>, mut child: Child) {
    tokio::spawn(async move {
        let _session = client;
        let _ = child.wait().await;
    });
}

async fn stop_session(client: RunningService<RoleClient, ClientConfig>, mut child: Child) {
    let _ = tokio::time::timeout(Duration::from_millis(250), client.cancel()).await;
    terminate_child_tree(&mut child).await;
}

async fn stop_session_after_failed_handshake(mut child: Child) {
    terminate_child_tree(&mut child).await;
}

/// Kills the child's whole process tree and reaps the direct child.
///
/// The child is spawned as its own process-group leader on Unix, so killing only the direct
/// child would leave helper processes spawned by an MCP server running.
async fn terminate_child_tree(child: &mut Child) {
    let pid = child.id();
    if !kill_process_tree(pid) {
        let _ = child.start_kill();
    }
    let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
}

/// Kills a whole process tree; `pub(crate)` so the child worker launcher reuses the one
/// platform-correct implementation (own process group on Unix, `taskkill /T /F` on Windows).
pub(crate) fn kill_process_tree(pid: Option<u32>) -> bool {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal};
        // The child leads its own process group; ESRCH means the group is already gone, which
        // is a confirmed termination rather than an unresolved one.
        pid.and_then(|pid| Pid::from_raw(pid.cast_signed()))
            .is_some_and(|group| {
                matches!(
                    rustix::process::kill_process_group(group, Signal::KILL),
                    Ok(()) | Err(rustix::io::Errno::SRCH)
                )
            })
    }
    #[cfg(windows)]
    {
        pid.is_some_and(|pid| {
            std::env::var_os("SystemRoot")
                .map(std::path::PathBuf::from)
                .map(|root| root.join("System32").join("taskkill.exe"))
                .and_then(|taskkill| {
                    std::process::Command::new(taskkill)
                        .args(["/PID", &pid.to_string(), "/T", "/F"])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status()
                        .ok()
                })
                .is_some_and(|status| status.success())
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

#[async_trait]
impl ToolExecutor for McpToolProxy {
    async fn execute(&self, request: &ToolCallRequest) -> Result<ToolCallOutcome, ToolError> {
        let tool_name = request.normalized_name.as_str();
        let Some((server_name, upstream_tool)) = Self::split_tool_name(tool_name) else {
            return Err(ToolError::InvalidArguments {
                tool: tool_name.to_string(),
                reason: "MCP tool name must be mcp__<server>__<tool>".to_string(),
            });
        };
        let Some(spec) = self.inner.servers.get(server_name) else {
            return Err(ToolError::Failed {
                tool: tool_name.to_string(),
                reason: format!("MCP server `{server_name}` is not configured"),
            });
        };
        let arguments = if request.arguments_json.trim().is_empty() {
            serde_json::Map::new()
        } else {
            match serde_json::from_str::<serde_json::Value>(&request.arguments_json) {
                Ok(serde_json::Value::Object(map)) => map,
                Ok(serde_json::Value::Null) => serde_json::Map::new(),
                Ok(_) => {
                    return Err(ToolError::InvalidArguments {
                        tool: tool_name.to_string(),
                        reason: "MCP tool arguments must be a JSON object".to_string(),
                    });
                }
                Err(error) => {
                    return Err(ToolError::InvalidArguments {
                        tool: tool_name.to_string(),
                        reason: format!("MCP tool arguments are not valid JSON: {error}"),
                    });
                }
            }
        };
        let cancellation = current_tool_scope()
            .map(|scope| scope.cancellation.clone())
            .unwrap_or_default();
        self.call_upstream(spec, upstream_tool, arguments, cancellation, tool_name)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::{Context, Poll};

    #[test]
    fn mcp_tool_names_must_have_server_and_tool_segments() {
        assert_eq!(
            McpToolProxy::split_tool_name("mcp__mock__write"),
            Some(("mock", "write"))
        );
        assert_eq!(McpToolProxy::split_tool_name("workspace.read"), None);
        assert_eq!(McpToolProxy::split_tool_name("mcp__mock"), None);
        assert_eq!(McpToolProxy::split_tool_name("mcp____write"), None);
    }

    fn one_poll_from_ready(polls: usize) -> impl Future<Output = u32> + Unpin {
        struct ReadyAfterPolls {
            remaining: usize,
        }
        impl Future for ReadyAfterPolls {
            type Output = u32;

            fn poll(mut self: std::pin::Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<u32> {
                if self.remaining == 0 {
                    Poll::Ready(7)
                } else {
                    self.remaining -= 1;
                    Poll::Pending
                }
            }
        }
        ReadyAfterPolls {
            remaining: polls.saturating_sub(1),
        }
    }

    #[tokio::test]
    async fn already_ready_response_wins_over_cancelled_token() {
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let mut response = std::future::ready(42_u32);
        match await_response_or_cancel(&mut response, &cancellation).await {
            WaitOutcome::Normal(value) => assert_eq!(value, 42),
            WaitOutcome::Cancelled => panic!("ready response must win over cancellation"),
        }
    }

    #[tokio::test]
    async fn response_ready_on_the_cancel_poll_cycle_is_not_reported_as_cancelled() {
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let mut response = one_poll_from_ready(2);
        match await_response_or_cancel(&mut response, &cancellation).await {
            WaitOutcome::Normal(value) => assert_eq!(value, 7),
            WaitOutcome::Cancelled => panic!("response completed in the cancel cycle"),
        }
    }

    #[tokio::test]
    async fn pending_response_with_cancelled_token_is_cancelled() {
        struct NeverReady;
        impl Future for NeverReady {
            type Output = u32;

            fn poll(self: std::pin::Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<u32> {
                Poll::Pending
            }
        }
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let mut response = NeverReady;
        assert!(matches!(
            await_response_or_cancel(&mut response, &cancellation).await,
            WaitOutcome::Cancelled
        ));
    }
}

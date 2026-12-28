// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Ledger-bound governed tool executor.
//!
//! Every governed tool call follows the RFC 0006 §2.5 order: authorization → `operations`
//! (`Executing`, committed in its own `BEGIN IMMEDIATE` transaction) → upstream call → terminal
//! write-back. A denied call produces zero upstream calls and no consumable ticket; a call
//! without a durable [`crate::kernel::policy_scope::ToolExecutionScope`] fails closed with
//! [`ToolError::LedgerBindingUnavailable`].

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;

use crate::contracts::errors::{PermissionError, StorageError, ToolError};
use crate::contracts::models::OperationId;
use crate::contracts::permissions::{PermissionDecision, PermissionRequest};
use crate::contracts::ports::{
    DenialExit, DenialSource, OperationOutcome, PermissionDenial, PermissionHandler,
    ToolCallOutcome, ToolCallRequest, ToolExecutor, ToolOperationFinish, ToolOperationLedger,
    ToolOperationStart,
};
use crate::kernel::json_digest::canonical_sha256;
use crate::kernel::policy::blast_radius_action;
use crate::kernel::policy_scope::{ToolCallRecord, ToolExecutionScope, current_tool_scope};

/// Governed executor that refuses calls without a durable operation binding.
///
/// The production wiring wraps the MCP proxy with this executor. Every call reads the active
/// [`crate::kernel::policy_scope::ToolExecutionScope`], consults the [`PermissionHandler`],
/// enforces the kernel `blast_radius` registry, commits the `Executing` row before invoking the
/// upstream executor, and records the terminal outcome afterwards.
pub struct LedgerBoundToolExecutor {
    state: Option<Arc<GovernedState>>,
}

struct GovernedState {
    permission: Arc<dyn PermissionHandler>,
    operations: Arc<dyn ToolOperationLedger>,
    upstream: Arc<dyn ToolExecutor>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    sequence: AtomicU64,
}

impl std::fmt::Debug for LedgerBoundToolExecutor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LedgerBoundToolExecutor")
            .field("bound", &self.state.is_some())
            .finish()
    }
}

impl LedgerBoundToolExecutor {
    /// Builds a governed executor over the persistent policy, ledger and upstream executor.
    pub fn new(
        permission: Arc<dyn PermissionHandler>,
        operations: Arc<dyn ToolOperationLedger>,
        upstream: Arc<dyn ToolExecutor>,
    ) -> Self {
        Self {
            state: Some(Arc::new(GovernedState {
                permission,
                operations,
                upstream,
                clock: Arc::new(system_epoch_millis),
                sequence: AtomicU64::new(0),
            })),
        }
    }

    /// Uses an explicit epoch-millisecond clock (for deterministic tests).
    pub fn with_clock(self, clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        let Self { state } = self;
        let Some(state) = state else {
            return Self::closed();
        };
        let permission = Arc::clone(&state.permission);
        let operations = Arc::clone(&state.operations);
        let upstream = Arc::clone(&state.upstream);
        let sequence = AtomicU64::new(state.sequence.load(Ordering::SeqCst));
        Self {
            state: Some(Arc::new(GovernedState {
                permission,
                operations,
                upstream,
                clock,
                sequence,
            })),
        }
    }

    /// Builds a closed executor that refuses every call (the non-persistent default).
    pub fn closed() -> Self {
        Self { state: None }
    }
}

impl Default for LedgerBoundToolExecutor {
    fn default() -> Self {
        Self::closed()
    }
}

#[async_trait]
impl ToolExecutor for LedgerBoundToolExecutor {
    async fn execute(&self, request: &ToolCallRequest) -> Result<ToolCallOutcome, ToolError> {
        let Some(state) = self.state.clone() else {
            return Err(ToolError::LedgerBindingUnavailable {
                tool: request.normalized_name.clone(),
            });
        };
        let Some(scope) = current_tool_scope() else {
            return Err(ToolError::LedgerBindingUnavailable {
                tool: request.normalized_name.clone(),
            });
        };
        let request = request.clone();
        let scope = Arc::clone(&scope);
        let in_flight = scope.enter_in_flight();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        // The governed work runs to a durable outcome even if the caller drops this future (for
        // example an Engine that races a tool call against turn cancellation): the terminal row or
        // cancellation evidence must not depend on the caller polling again.
        tokio::spawn(async move {
            let task_scope = Arc::clone(&scope);
            let outcome = crate::kernel::policy_scope::with_tool_scope(scope, async move {
                state.run(request, &task_scope).await
            })
            .await;
            drop(in_flight);
            let _ = sender.send(outcome);
        });
        receiver.await.unwrap_or_else(|_| {
            Err(ToolError::Failed {
                tool: String::new(),
                reason: "the governed tool task stopped without a result".to_string(),
            })
        })
    }
}

impl GovernedState {
    async fn refuse(
        &self,
        scope: &ToolExecutionScope,
        request: &ToolCallRequest,
        exit: DenialExit,
        mut reason: String,
    ) -> ToolError {
        let row = PermissionDenial {
            source: DenialSource::Governed,
            scope_hash: canonical_sha256(&serde_json::json!([
                scope.task_id.as_str(),
                scope.attempt_id.as_str()
            ])),
            session_hash: canonical_sha256(&serde_json::json!(scope.session_id.as_str())),
            call_hash: Some(canonical_sha256(&serde_json::json!(request.call_id))),
            tool_hash: canonical_sha256(&serde_json::json!(request.normalized_name)),
            input_hash: input_hash(&request.arguments_json),
            exit,
            timestamp_millis: (self.clock)(),
        };
        // Audit failure must never turn a denial into a retryable operation.
        if self.operations.append_permission_denial(row).await.is_err() {
            reason.push_str(" (permission audit unavailable)");
        }
        record(scope, request, false, None, Some(reason.clone()), None);
        ToolError::Denied {
            tool: request.normalized_name.clone(),
            reason,
        }
    }

    async fn run(
        &self,
        request: ToolCallRequest,
        scope: &ToolExecutionScope,
    ) -> Result<ToolCallOutcome, ToolError> {
        let tool = request.normalized_name.clone();
        let permission_request = PermissionRequest {
            session_id: scope.session_id.clone(),
            task_id: Some(scope.task_id.clone()),
            track: scope.track,
            normalized_tool_name: tool.clone(),
            raw_input: request.arguments_json.clone(),
            workdir: scope.workdir.clone(),
            mcp_server: mcp_server_of(&tool),
        };

        match self.permission.decide(&permission_request).await {
            Ok(PermissionDecision::AllowOnce) => {}
            Ok(PermissionDecision::Deny { reason }) => {
                return Err(self
                    .refuse(scope, &request, DenialExit::DeniedByPep, reason)
                    .await);
            }
            Err(error) => {
                let reason = permission_error_reason(&error);
                return Err(self
                    .refuse(scope, &request, DenialExit::Rejected, reason)
                    .await);
            }
        }

        // Both the PermissionHandler and this executor read the same kernel registry: even a
        // handler that returned AllowOnce cannot release a blast_radius action here.
        if let Some(action) =
            blast_radius_action(&tool, &request.arguments_json, Some(scope.workdir.as_str()))
        {
            let reason = format!(
                "blast_radius action `{}` requires human approval and cannot be auto-released by the executor: {}",
                action.id, action.description
            );
            return Err(self
                .refuse(scope, &request, DenialExit::Rejected, reason)
                .await);
        }

        let operation_id = self.next_operation_id();
        let args_hash = input_hash(&request.arguments_json);
        let started_at = (self.clock)();
        let start = ToolOperationStart {
            operation_id: operation_id.clone(),
            task_id: scope.task_id.clone(),
            attempt_id: scope.attempt_id.clone(),
            session_id: scope.session_id.as_str().to_string(),
            tool_name: tool.clone(),
            args_hash,
            idempotency_key: None,
            timestamp_millis: started_at,
        };
        if let Err(error) = self.operations.begin_tool_operation(start).await {
            let reason = format!("durable operation binding failed: {error}");
            record(
                scope,
                &request,
                false,
                Some(operation_id.as_str().to_string()),
                Some(reason.clone()),
                None,
            );
            // Fail-closed: the upstream is not called when the Executing row did not commit.
            return Err(ToolError::Failed { tool, reason });
        }

        if scope.is_cancelled() {
            let reason = "cancelled before the upstream call started".to_string();
            match self
                .finish(
                    operation_id.as_str(),
                    OperationOutcome::Cancelled,
                    None,
                    Some(reason.clone()),
                )
                .await
            {
                Ok(()) => {
                    record(
                        scope,
                        &request,
                        false,
                        Some(operation_id.as_str().to_string()),
                        Some(reason.clone()),
                        None,
                    );
                    return Err(ToolError::Cancelled { tool, reason });
                }
                Err(write_reason) => {
                    record(
                        scope,
                        &request,
                        false,
                        Some(operation_id.as_str().to_string()),
                        Some(write_reason.clone()),
                        None,
                    );
                    return Err(ToolError::Failed {
                        tool,
                        reason: write_reason,
                    });
                }
            }
        }

        match self.upstream.execute(&request).await {
            Ok(outcome) => {
                let result_json = Some(outcome.output_json.clone());
                let operation_outcome = if outcome.ok {
                    OperationOutcome::Succeeded
                } else {
                    OperationOutcome::Failed
                };
                match self
                    .finish(operation_id.as_str(), operation_outcome, result_json, None)
                    .await
                {
                    Ok(()) => {
                        record(
                            scope,
                            &request,
                            outcome.ok,
                            Some(operation_id.as_str().to_string()),
                            (!outcome.ok).then(|| outcome.output_json.clone()),
                            Some(outcome.output_json.clone()),
                        );
                        Ok(outcome)
                    }
                    Err(reason) => {
                        record(
                            scope,
                            &request,
                            false,
                            Some(operation_id.as_str().to_string()),
                            Some(reason.clone()),
                            Some(outcome.output_json),
                        );
                        Err(ToolError::Failed { tool, reason })
                    }
                }
            }
            Err(ToolError::Cancelled { reason, .. }) => {
                // Cancellation is recorded only after the upstream confirmed the stop: the
                // cancellation record and the `Cancelled` terminal row share one transaction.
                match self
                    .finish(
                        operation_id.as_str(),
                        OperationOutcome::Cancelled,
                        None,
                        Some(reason.clone()),
                    )
                    .await
                {
                    Ok(()) => {
                        record(
                            scope,
                            &request,
                            false,
                            Some(operation_id.as_str().to_string()),
                            Some(reason.clone()),
                            None,
                        );
                        Err(ToolError::Cancelled { tool, reason })
                    }
                    Err(write_reason) => {
                        record(
                            scope,
                            &request,
                            false,
                            Some(operation_id.as_str().to_string()),
                            Some(write_reason.clone()),
                            None,
                        );
                        Err(ToolError::Failed {
                            tool,
                            reason: write_reason,
                        })
                    }
                }
            }
            Err(ToolError::CancellationUnconfirmed { .. }) => {
                // No terminal row and no cancellation record: the row stays `Executing` so
                // restart reconciliation turns it into `Unknown` without replaying it.
                let reason =
                    "cancellation unconfirmed: upstream stop was not proven; operation remains Executing"
                        .to_string();
                record(
                    scope,
                    &request,
                    false,
                    Some(operation_id.as_str().to_string()),
                    Some(reason),
                    None,
                );
                Err(ToolError::CancellationUnconfirmed { tool })
            }
            Err(error) => {
                let reason = error.to_string();
                let output_json = serde_json::json!({ "error": reason }).to_string();
                match self
                    .finish(
                        operation_id.as_str(),
                        OperationOutcome::Failed,
                        Some(output_json.clone()),
                        None,
                    )
                    .await
                {
                    Ok(()) => {
                        record(
                            scope,
                            &request,
                            false,
                            Some(operation_id.as_str().to_string()),
                            Some(reason),
                            Some(output_json.clone()),
                        );
                        Ok(ToolCallOutcome {
                            ok: false,
                            output_json,
                        })
                    }
                    Err(write_reason) => {
                        record(
                            scope,
                            &request,
                            false,
                            Some(operation_id.as_str().to_string()),
                            Some(write_reason.clone()),
                            Some(output_json),
                        );
                        Err(ToolError::Failed {
                            tool,
                            reason: write_reason,
                        })
                    }
                }
            }
        }
    }

    async fn finish(
        &self,
        operation_id: &str,
        outcome: OperationOutcome,
        result_json: Option<String>,
        cancellation_reason: Option<String>,
    ) -> Result<(), String> {
        let finish = ToolOperationFinish {
            operation_id: OperationId::new(operation_id),
            outcome,
            result_json,
            cancellation_reason,
            timestamp_millis: (self.clock)(),
        };
        self.operations
            .finish_tool_operation(finish)
            .await
            .map_err(|error: StorageError| format!("terminal operation write failed: {error}"))
    }

    fn next_operation_id(&self) -> OperationId {
        let sequence = self.sequence.fetch_add(1, Ordering::SeqCst);
        let mut random = [0_u8; 16];
        let random_hex = match getrandom::fill(&mut random) {
            Ok(()) => random
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
            Err(_) => format!("{:016x}{:016x}", (self.clock)(), sequence),
        };
        OperationId::new(format!("op-{random_hex}"))
    }
}

fn record(
    scope: &ToolExecutionScope,
    request: &ToolCallRequest,
    ok: bool,
    operation_id: Option<String>,
    error: Option<String>,
    output_json: Option<String>,
) {
    scope.record(ToolCallRecord {
        call_id: request.call_id.clone(),
        normalized_name: request.normalized_name.clone(),
        ok,
        operation_id,
        error,
        output_json,
    });
}

fn mcp_server_of(normalized_tool_name: &str) -> Option<String> {
    normalized_tool_name
        .strip_prefix("mcp__")
        .and_then(|rest| rest.split_once("__"))
        .map(|(server, _)| server.to_string())
}

fn input_hash(raw: &str) -> String {
    canonical_sha256(
        &serde_json::from_str(raw).unwrap_or_else(|_| serde_json::Value::String(raw.into())),
    )
}

fn permission_error_reason(error: &PermissionError) -> String {
    format!("permission decision failed: {error}")
}

fn system_epoch_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RejectAll;

    #[async_trait]
    impl PermissionHandler for RejectAll {
        async fn decide(
            &self,
            _request: &PermissionRequest,
        ) -> Result<PermissionDecision, PermissionError> {
            Ok(PermissionDecision::Deny {
                reason: "denied by test handler".to_string(),
            })
        }
    }

    struct NeverCalled;

    #[async_trait]
    impl ToolExecutor for NeverCalled {
        async fn execute(&self, _request: &ToolCallRequest) -> Result<ToolCallOutcome, ToolError> {
            panic!("the upstream executor must not be called when the binding is missing");
        }
    }

    struct NoopLedger;

    #[async_trait]
    impl ToolOperationLedger for NoopLedger {
        async fn append_permission_denial(&self, _: PermissionDenial) -> Result<(), StorageError> {
            Ok(())
        }

        async fn begin_tool_operation(
            &self,
            _start: ToolOperationStart,
        ) -> Result<(), StorageError> {
            Ok(())
        }

        async fn finish_tool_operation(
            &self,
            _finish: ToolOperationFinish,
        ) -> Result<(), StorageError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn closed_executor_fails_closed_without_durable_binding() {
        let executor = LedgerBoundToolExecutor::closed();
        let request = ToolCallRequest {
            call_id: "call".to_string(),
            normalized_name: "mcp__server__tool".to_string(),
            arguments_json: "{}".to_string(),
        };
        assert!(matches!(
            executor.execute(&request).await,
            Err(ToolError::LedgerBindingUnavailable { .. })
        ));
    }

    #[tokio::test]
    async fn bound_executor_fails_closed_outside_a_scope() {
        let executor = LedgerBoundToolExecutor::new(
            Arc::new(RejectAll),
            Arc::new(NoopLedger),
            Arc::new(NeverCalled),
        );
        let request = ToolCallRequest {
            call_id: "call".to_string(),
            normalized_name: "mcp__server__tool".to_string(),
            arguments_json: "{}".to_string(),
        };
        assert!(matches!(
            executor.execute(&request).await,
            Err(ToolError::LedgerBindingUnavailable { .. })
        ));
    }
}

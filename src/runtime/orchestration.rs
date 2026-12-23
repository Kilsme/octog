// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Child-Task orchestrator (RFC 0006 §2.1–§2.2).
//!
//! The orchestrator implements [`ToolExecutor`] for the `sys_*` tools and is installed as the
//! **upstream** of the governed executor, so every call still passes the `PermissionHandler`
//! and gets its `operations(Executing)` row before it runs. It has no bypass path.
//!
//! Wake rules (C-05): a child failure or a child completion with every descendant terminal
//! wakes the parked parent; a partial completion and a child `NeedsHumanCheck` only deliver
//! to the inbox. A wake is coalesced by `(parent_task_id, parent_attempt_id)`.

use std::sync::Arc;

use async_trait::async_trait;

use crate::contracts::errors::ToolError;
use crate::contracts::models::{AttemptId, TaskId, TaskStatus};
use crate::contracts::orchestration::{
    AgentInbox, AgentResolver, CreateChildOutcome, CreateChildRequest, InboxDelivery, InboxKind,
    ParentWait, ParentWaitRepository, Purpose, SubTaskLineage, SubTaskRepository, WakeOutcome,
};
use crate::contracts::ports::{TaskRepository, ToolCallOutcome, ToolCallRequest, ToolExecutor};
use crate::kernel::policy_scope::current_tool_scope;

/// Default `max_dispatches_per_turn` (RFC 0006 §2.6, Polly).
pub const DEFAULT_DISPATCH_QUOTA: u32 = 6;

/// Default parent wait deadline (RFC 0006 §2.4 `ask_timeout`), in milliseconds.
pub const DEFAULT_ASK_TIMEOUT_MILLIS: u64 = 10 * 60 * 1000;

/// Clock used for deadlines and timestamps.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// Child-Task orchestrator over the orchestration repositories.
pub struct SubTaskOrchestrator<S, I, W, T> {
    subtasks: Arc<S>,
    inbox: Arc<I>,
    waits: Arc<W>,
    tasks: Arc<T>,
    agents: Arc<dyn AgentResolver>,
    clock: Clock,
    quota_limit: u32,
    ask_timeout_millis: u64,
}

impl<S, I, W, T> std::fmt::Debug for SubTaskOrchestrator<S, I, W, T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SubTaskOrchestrator")
            .field("quota_limit", &self.quota_limit)
            .field("ask_timeout_millis", &self.ask_timeout_millis)
            .finish()
    }
}

impl<S, I, W, T> SubTaskOrchestrator<S, I, W, T> {
    /// Builds an orchestrator with the RFC default quota and wait deadline.
    pub fn new(
        subtasks: Arc<S>,
        inbox: Arc<I>,
        waits: Arc<W>,
        tasks: Arc<T>,
        agents: Arc<dyn AgentResolver>,
        clock: Clock,
    ) -> Self {
        Self {
            subtasks,
            inbox,
            waits,
            tasks,
            agents,
            clock,
            quota_limit: DEFAULT_DISPATCH_QUOTA,
            ask_timeout_millis: DEFAULT_ASK_TIMEOUT_MILLIS,
        }
    }

    /// Uses an explicit dispatch quota per parent Attempt.
    pub fn with_quota_limit(mut self, quota_limit: u32) -> Self {
        self.quota_limit = quota_limit;
        self
    }

    /// Uses an explicit parent wait deadline.
    pub fn with_ask_timeout_millis(mut self, ask_timeout_millis: u64) -> Self {
        self.ask_timeout_millis = ask_timeout_millis;
        self
    }
}

/// Normalized `sys_*` tool names.
pub mod tool_names {
    /// `sys_session_send`.
    pub const SESSION_SEND: &str = "sys_session_send";
    /// `sys_read_inbox`.
    pub const READ_INBOX: &str = "sys_read_inbox";
}

/// Arguments of `sys_session_send`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionSendRequest {
    /// Agent (peer) the child runs as.
    pub agent: String,
    /// Slot title, unique within the parent.
    pub title: String,
    /// Message handed to the child.
    pub message: String,
}

/// Result of `sys_session_send`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SessionSendResult {
    /// Child Task id.
    pub child_task_id: TaskId,
    /// Whether the slot was created or re-entered.
    pub created: bool,
    /// Dispatches used / limit of the parent Attempt.
    pub quota_used: u32,
    /// Limit of the parent Attempt.
    pub quota_limit: u32,
    /// Engine the child runs on.
    pub engine_id: String,
}

/// Why a `sys_session_send` was refused at the orchestration boundary.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum SendRefusal {
    /// The agent is not declared in the directory, or does not allow spawning.
    #[error("agent `{agent}` is not a spawnable declared agent")]
    UnknownAgent {
        /// Agent name.
        agent: String,
    },
    /// The parent is not in a state that can dispatch.
    #[error("parent task is not Running")]
    ParentNotRunning,
    /// The quota of the parent Attempt is exhausted.
    #[error("dispatch quota exhausted: {used}/{limit}")]
    QuotaExhausted {
        /// Dispatches used.
        used: u32,
        /// Limit.
        limit: u32,
    },
    /// Persistence failed.
    #[error(transparent)]
    Storage(#[from] crate::contracts::errors::StorageError),
}

impl<S, I, W, T> SubTaskOrchestrator<S, I, W, T>
where
    S: SubTaskRepository,
    I: AgentInbox,
    W: ParentWaitRepository,
    T: TaskRepository,
{
    /// Creates (or re-enters) the `(parent, title)` slot. Quota and creation commit together.
    pub async fn session_send(
        &self,
        parent: &ToolExecutionIdentity,
        request: SessionSendRequest,
    ) -> Result<SessionSendResult, SendRefusal> {
        let agent = self
            .agents
            .resolve(&request.agent)
            .ok_or(SendRefusal::UnknownAgent {
                agent: request.agent.clone(),
            })?;
        if !agent.spawn {
            return Err(SendRefusal::UnknownAgent {
                agent: request.agent,
            });
        }
        let title = request.title.trim().to_string();
        if title.is_empty() {
            return Err(crate::contracts::errors::StorageError::PreconditionFailed {
                reason: "sys_session_send requires a non-empty title".to_string(),
            }
            .into());
        }
        // The purpose is bound by the standing authorization in C-6; until then a declared
        // peer dispatches as `implement` and the governance boundary still gates its tools.
        let purpose = Purpose::Implement;
        let lineage = SubTaskLineage {
            task_id: TaskId::new(format!("{}-{}", parent.task_id.as_str(), slug(&title))),
            parent_task_id: parent.task_id.clone(),
            parent_attempt_id: parent.attempt_id.clone(),
            root_task_id: parent.root_task_id.clone(),
            title,
            agent: agent.name.clone(),
            purpose,
            snapshot_hash: parent.snapshot_hash.clone(),
        };
        let outcome = match self
            .subtasks
            .create_child(CreateChildRequest {
                lineage,
                quota_limit: self.quota_limit,
                timestamp_millis: (self.clock)(),
            })
            .await
        {
            Ok(outcome) => outcome,
            // An exhausted quota is a governed refusal, not a storage fault: the model must see
            // "quota exhausted", never a failed tool call it may retry.
            Err(crate::contracts::errors::StorageError::PreconditionFailed { reason })
                if reason.contains("dispatch quota exhausted") =>
            {
                let used = self
                    .subtasks
                    .quota_used(&parent.task_id, &parent.attempt_id)
                    .await?;
                return Err(SendRefusal::QuotaExhausted {
                    used,
                    limit: self.quota_limit,
                });
            }
            Err(error) => return Err(error.into()),
        };
        let used = self
            .subtasks
            .quota_used(&parent.task_id, &parent.attempt_id)
            .await?;
        let created = matches!(outcome, CreateChildOutcome::Created(_));
        let lineage = match outcome {
            CreateChildOutcome::Created(lineage) | CreateChildOutcome::Existing(lineage) => lineage,
        };
        let _ = request.message;
        Ok(SessionSendResult {
            child_task_id: lineage.task_id,
            created,
            quota_used: used,
            quota_limit: self.quota_limit,
            engine_id: agent.executor.config.harness,
        })
    }

    /// Parks the parent at the end of a brain turn that left non-terminal descendants.
    pub async fn park_parent(
        &self,
        parent: &ToolExecutionIdentity,
    ) -> Result<bool, crate::contracts::errors::StorageError> {
        let children = self.subtasks.children(&parent.task_id).await?;
        let pending = has_pending_children(&self.tasks, &children).await?;
        if !pending {
            return Ok(false);
        }
        let now = (self.clock)();
        self.waits
            .park(
                ParentWait {
                    parent_task_id: parent.task_id.clone(),
                    parent_attempt_id: parent.attempt_id.clone(),
                    deadline_millis: now.saturating_add(self.ask_timeout_millis),
                },
                now,
            )
            .await?;
        Ok(true)
    }

    /// Records a child's terminal outcome and applies the wake rules (C-05).
    ///
    /// Returns `true` when the parent was woken.
    pub async fn on_child_terminal(
        &self,
        child_task_id: &TaskId,
        status: TaskStatus,
    ) -> Result<bool, crate::contracts::errors::StorageError> {
        let Some(lineage) = self.subtasks.lineage(child_task_id).await? else {
            return Ok(false);
        };
        let kind = match status {
            TaskStatus::Completed => InboxKind::Completed,
            TaskStatus::Failed | TaskStatus::Cancelled => InboxKind::Failed,
            TaskStatus::NeedsHumanCheck => InboxKind::NeedsHumanCheck,
            _ => return Ok(false),
        };
        let now = (self.clock)();
        self.inbox
            .deliver(InboxDelivery {
                parent_task_id: lineage.parent_task_id.clone(),
                key: format!("child-{child_task_id}-{}", kind.as_str()),
                child_task_id: child_task_id.clone(),
                kind,
                timestamp_millis: now,
            })
            .await?;
        if !kind.wakes_parent() {
            return Ok(false);
        }
        let siblings = self.subtasks.children(&lineage.parent_task_id).await?;
        let all_terminal = !has_pending_children(&self.tasks, &siblings).await?;
        let should_wake = kind == InboxKind::Failed || all_terminal;
        if !should_wake {
            return Ok(false);
        }
        Ok(self
            .waits
            .wake(&lineage.parent_task_id, &lineage.parent_attempt_id, now)
            .await?
            == WakeOutcome::Woken)
    }

    /// Reads and consumes the parent's unread inbox entries.
    pub async fn read_inbox(
        &self,
        parent: &ToolExecutionIdentity,
    ) -> Result<Vec<InboxSummary>, crate::contracts::errors::StorageError> {
        let unread = self.inbox.unread(&parent.task_id).await?;
        if unread.is_empty() {
            return Ok(Vec::new());
        }
        let keys: Vec<String> = unread.iter().map(|entry| entry.key.clone()).collect();
        self.inbox
            .consume(&parent.task_id, &keys, (self.clock)())
            .await?;
        Ok(unread
            .into_iter()
            .map(|entry| InboxSummary {
                child_task_id: entry.child_task_id,
                kind: entry.kind,
            })
            .collect())
    }
}

/// One consumed inbox entry, as returned by `sys_read_inbox`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct InboxSummary {
    /// Child the entry is about.
    pub child_task_id: TaskId,
    /// Entry kind.
    pub kind: InboxKind,
}

/// The durable identity of the turn that issues a `sys_*` call.
#[derive(Debug, Clone)]
pub struct ToolExecutionIdentity {
    /// Parent Task.
    pub task_id: TaskId,
    /// Parent Attempt.
    pub attempt_id: AttemptId,
    /// Root Task of the tree.
    pub root_task_id: TaskId,
    /// Snapshot digest bound to the turn.
    pub snapshot_hash: String,
}

async fn has_pending_children<T: TaskRepository>(
    tasks: &Arc<T>,
    children: &[SubTaskLineage],
) -> Result<bool, crate::contracts::errors::StorageError> {
    for child in children {
        if !tasks.get(&child.task_id).await?.status.is_terminal() {
            return Ok(true);
        }
    }
    // Every child is terminal: nothing is pending.
    Ok(false)
}

fn slug(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for character in value.chars() {
        if character.is_ascii_alphanumeric() {
            out.push(character.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

#[async_trait]
impl<S, I, W, T> ToolExecutor for SubTaskOrchestrator<S, I, W, T>
where
    S: SubTaskRepository + 'static,
    I: AgentInbox + 'static,
    W: ParentWaitRepository + 'static,
    T: TaskRepository + 'static,
{
    async fn execute(&self, request: &ToolCallRequest) -> Result<ToolCallOutcome, ToolError> {
        let tool = request.normalized_name.clone();
        let Some(scope) = current_tool_scope() else {
            return Err(ToolError::LedgerBindingUnavailable { tool });
        };
        let identity = ToolExecutionIdentity {
            task_id: scope.task_id.clone(),
            attempt_id: scope.attempt_id.clone(),
            root_task_id: scope.task_id.clone(),
            snapshot_hash: scope.snapshot_hash.clone(),
        };
        let deny = |reason: String| {
            Ok(ToolCallOutcome {
                ok: false,
                output_json: serde_json::json!({ "error": reason }).to_string(),
            })
        };
        match tool.as_str() {
            tool_names::SESSION_SEND => {
                let parsed: SessionSendRequest = serde_json::from_str(&request.arguments_json)
                    .map_err(|error| ToolError::InvalidArguments {
                        tool: tool.clone(),
                        reason: error.to_string(),
                    })?;
                match self.session_send(&identity, parsed).await {
                    Ok(result) => Ok(ToolCallOutcome {
                        ok: true,
                        output_json: serde_json::to_string(&result).unwrap_or_default(),
                    }),
                    Err(SendRefusal::Storage(error)) => Err(ToolError::Failed {
                        tool,
                        reason: error.to_string(),
                    }),
                    Err(refusal) => deny(refusal.to_string()),
                }
            }
            tool_names::READ_INBOX => match self.read_inbox(&identity).await {
                Ok(entries) => Ok(ToolCallOutcome {
                    ok: true,
                    output_json: serde_json::to_string(&entries).unwrap_or_default(),
                }),
                Err(error) => Err(ToolError::Failed {
                    tool,
                    reason: error.to_string(),
                }),
            },
            _ => Err(ToolError::Denied {
                tool,
                reason: "not an orchestration tool".to_string(),
            }),
        }
    }
}

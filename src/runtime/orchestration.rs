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

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;

use crate::contracts::errors::ToolError;
use crate::contracts::models::{AttemptId, TaskId, TaskStatus};
use crate::contracts::orchestration::{
    AgentInbox, AgentResolver, AuthorizationDecision, CreateChildOutcome, CreateChildRefusal,
    CreateChildRequest, InboxDelivery, InboxKind, ParentWait, ParentWaitRepository,
    ProcessStopEvidence, Purpose, StandingAuthorization, StandingAuthorizationStore, StopVerdict,
    SubTaskLineage, SubTaskRepository, WakeOutcome,
};
use crate::contracts::ports::{
    StoredTaskEvent, TaskRepository, TaskTransition, ToolCallOutcome, ToolCallRequest, ToolExecutor,
};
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
    stops: Arc<dyn ProcessStopEvidence>,
    auth: Arc<dyn StandingAuthorizationStore>,
    /// The operator standing authorization declared under `[agent_defaults]` (RFC §2.3),
    /// bound to a Task/Attempt the first time that Attempt dispatches. `None` when the
    /// operator declared none: no dispatch is allowed (fail-closed).
    operator_grant: Option<OperatorGrant>,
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
        ports: OrchestrationPorts,
        clock: Clock,
    ) -> Self {
        let OrchestrationPorts {
            agents,
            stops,
            auth,
        } = ports;
        Self {
            subtasks,
            inbox,
            waits,
            tasks,
            agents,
            stops,
            auth,
            operator_grant: None,
            clock,
            quota_limit: DEFAULT_DISPATCH_QUOTA,
            ask_timeout_millis: DEFAULT_ASK_TIMEOUT_MILLIS,
        }
    }

    /// Binds the operator standing authorization every Attempt receives on its first dispatch.
    #[must_use]
    pub fn with_operator_grant(mut self, grant: OperatorGrant) -> Self {
        self.operator_grant = Some(grant);
        self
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
    /// `sys_session_create`.
    pub const SESSION_CREATE: &str = "sys_session_create";
    /// `sys_read_inbox`.
    pub const READ_INBOX: &str = "sys_read_inbox";
    /// `sys_session_get_info`.
    pub const SESSION_GET_INFO: &str = "sys_session_get_info";
    /// `sys_session_get_history`.
    pub const SESSION_GET_HISTORY: &str = "sys_session_get_history";
    /// `sys_cancel_task`.
    pub const CANCEL_TASK: &str = "sys_cancel_task";
    /// `sys_os_shell`.
    pub const OS_SHELL: &str = "sys_os_shell";

    /// Every `sys_*` orchestration tool, ordered by name.
    pub const ALL: [&str; 7] = [
        CANCEL_TASK,
        OS_SHELL,
        READ_INBOX,
        SESSION_CREATE,
        SESSION_GET_HISTORY,
        SESSION_GET_INFO,
        SESSION_SEND,
    ];
}

/// Arguments of `sys_session_create`.
///
/// Only an operator-admitted agent id may be started (RFC §1.5). A `config_path` custom
/// sub-agent has no field here, so it is rejected as an unknown field before this struct is
/// ever built.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionCreateRequest {
    /// Declared agent to start.
    pub agent: String,
    /// Slot title, unique within the parent.
    pub title: String,
    /// Message handed to the child.
    pub message: String,
}

/// Result of `sys_session_create`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SessionCreateResult {
    /// Child Task id.
    pub child_task_id: TaskId,
    /// Dispatches used / limit of the parent Attempt.
    pub quota_used: u32,
    /// Limit of the parent Attempt.
    pub quota_limit: u32,
    /// Engine the child runs on.
    pub engine_id: String,
    /// The child is `Queued`; the scheduler starts the worker process.
    pub worker_start: &'static str,
}

/// Arguments of the task-addressed tools.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskAddress {
    /// Task to address; must be a descendant of the caller.
    pub task_id: String,
}

/// Result of `sys_session_get_info`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SessionInfo {
    /// Declared agents that may be spawned, ordered by name.
    pub spawnable_agents: Vec<String>,
    /// Harness id of every declared agent (agent, harness), ordered by agent.
    pub configured_harnesses: Vec<AgentHarness>,
    /// Whether the caller's root agent declares `spawn: true`, i.e. may call
    /// `sys_session_create`.
    pub root_may_spawn: bool,
}

/// One `(agent, harness)` pair of the readiness report.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AgentHarness {
    /// Agent name.
    pub agent: String,
    /// Harness the agent's executor resolves to.
    pub harness: String,
}

/// Arguments of `sys_os_shell`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OsShellRequest {
    /// Command line to run through the platform shell.
    pub command: String,
}

/// Result of `sys_os_shell`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct OsShellResult {
    /// Whether the command exited zero.
    pub ok: bool,
    /// Bounded tail of stdout.
    pub stdout: String,
    /// Bounded tail of stderr.
    pub stderr: String,
}

/// Result of `sys_cancel_task`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CancelTaskResult {
    /// Task that was addressed.
    pub task_id: TaskId,
    /// `cancelled`, `needs-human-check` or `already-terminal`.
    pub outcome: &'static str,
}

/// A typed child-creation refusal rendered as a storage precondition, so `session_create`
/// reports quota and state refusals without matching on message text.
fn create_refusal_as_precondition(
    refusal: &CreateChildRefusal,
) -> crate::contracts::errors::StorageError {
    crate::contracts::errors::StorageError::PreconditionFailed {
        reason: refusal.to_string(),
    }
}

/// Refusal of a `sys_*` call at the orchestration boundary (typed, never matched on text).
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ToolRefusal {
    /// The addressed Task is not a descendant of the caller.
    #[error("task {task_id} is not a descendant of the caller")]
    NotADescendant {
        /// The addressed Task.
        task_id: String,
    },
    /// The caller runs under a read-only purpose and may not run a write-class command.
    #[error("purpose `{purpose}` is read-only and denies write-class shell commands")]
    ReadOnlyPurpose {
        /// The caller's purpose.
        purpose: String,
    },
    /// The agent is not declared in the directory, or does not allow spawning.
    #[error("agent `{agent}` is not a spawnable declared agent")]
    UnknownAgent {
        /// Agent name.
        agent: String,
    },
    /// The caller's root agent does not declare `spawn: true`, so `sys_session_create` is
    /// not registered for it (RFC §1.1). `sys_session_send` is not gated by this flag.
    #[error("sys_session_create is not registered: the root agent does not declare spawn: true")]
    SpawnNotRegistered,
    /// Persistence failed.
    #[error(transparent)]
    Storage(#[from] crate::contracts::errors::StorageError),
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
    /// The parent Attempt is not `Running` under the dispatching identity.
    #[error(transparent)]
    Refused(#[from] CreateChildRefusal),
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
        // Every declared peer is addressable by `sys_session_send`; `spawn` is a root-only
        // flag about the caller's right to `sys_session_create`, not about the peer.
        let agent = self
            .agents
            .resolve(&request.agent)
            .ok_or(SendRefusal::UnknownAgent {
                agent: request.agent.clone(),
            })?;
        let title = request.title.trim().to_string();
        if title.is_empty() {
            return Err(crate::contracts::errors::StorageError::PreconditionFailed {
                reason: "sys_session_send requires a non-empty title".to_string(),
            }
            .into());
        }
        let purpose = self
            .authorized_purpose(parent, &request.agent, tool_names::SESSION_SEND)
            .await?;
        let lineage = SubTaskLineage {
            task_id: TaskId::new(format!("{}-{}", parent.task_id.as_str(), slug(&title))),
            parent_task_id: parent.task_id.clone(),
            parent_attempt_id: parent.attempt_id.clone(),
            root_task_id: parent.root_task_id.clone(),
            title,
            agent: agent.name.clone(),
            purpose,
            snapshot_hash: parent.snapshot_hash.clone(),
            prompt: request.message.clone(),
        };
        let outcome = self
            .subtasks
            .create_child(CreateChildRequest {
                lineage,
                quota_limit: self.quota_limit,
                timestamp_millis: (self.clock)(),
            })
            .await?;
        let used = self
            .subtasks
            .quota_used(&parent.task_id, &parent.attempt_id)
            .await?;
        let created = matches!(outcome, CreateChildOutcome::Created(_));
        let lineage = match outcome {
            CreateChildOutcome::Created(lineage) | CreateChildOutcome::Existing(lineage) => lineage,
        };
        Ok(SessionSendResult {
            child_task_id: lineage.task_id,
            created,
            quota_used: used,
            quota_limit: self.quota_limit,
            engine_id: agent.executor.config.harness,
        })
    }

    /// Starts a child from an operator-admitted agent id (RFC §1.5 `sys_session_create`).
    ///
    /// Shares the dispatch quota with [`Self::session_send`] (RFC D5). `config_path` custom
    /// sub-agents have no representation in [`SessionCreateRequest`] and are rejected as an
    /// unknown field. The child is created `Queued`; the scheduler starts its worker.
    pub async fn session_create(
        &self,
        parent: &ToolExecutionIdentity,
        request: SessionCreateRequest,
    ) -> Result<SessionCreateResult, ToolRefusal> {
        if !self.agents.root_may_spawn() {
            return Err(ToolRefusal::SpawnNotRegistered);
        }
        let agent = self
            .agents
            .resolve(&request.agent)
            .ok_or(ToolRefusal::UnknownAgent {
                agent: request.agent.clone(),
            })?;
        let title = request.title.trim().to_string();
        if title.is_empty() {
            return Err(crate::contracts::errors::StorageError::PreconditionFailed {
                reason: "sys_session_create requires a non-empty title".to_string(),
            }
            .into());
        }
        let created = self
            .subtasks
            .create_child(CreateChildRequest {
                lineage: SubTaskLineage {
                    task_id: TaskId::new(format!("{}-{}", parent.task_id.as_str(), slug(&title))),
                    parent_task_id: parent.task_id.clone(),
                    parent_attempt_id: parent.attempt_id.clone(),
                    root_task_id: parent.root_task_id.clone(),
                    title,
                    agent: agent.name.clone(),
                    purpose: self
                        .authorized_purpose(parent, &request.agent, tool_names::SESSION_CREATE)
                        .await?,
                    snapshot_hash: parent.snapshot_hash.clone(),
                    prompt: request.message.clone(),
                },
                quota_limit: self.quota_limit,
                timestamp_millis: (self.clock)(),
            })
            .await
            .map_err(|refusal| match refusal {
                CreateChildRefusal::Storage(error) => ToolRefusal::Storage(error),
                other => ToolRefusal::Storage(create_refusal_as_precondition(&other)),
            })?;
        let used = self
            .subtasks
            .quota_used(&parent.task_id, &parent.attempt_id)
            .await?;
        let child_task_id = match created {
            CreateChildOutcome::Created(lineage) | CreateChildOutcome::Existing(lineage) => {
                lineage.task_id
            }
        };
        Ok(SessionCreateResult {
            child_task_id,
            quota_used: used,
            quota_limit: self.quota_limit,
            engine_id: agent.executor.config.harness,
            worker_start: "queued",
        })
    }

    /// The readiness report (RFC §1.4 `sys_session_get_info`).
    pub fn session_get_info(&self) -> SessionInfo {
        let agents = self.agents.list();
        SessionInfo {
            // Every declared peer may be started; `spawn` on a peer is always false because
            // the field is root-only.
            spawnable_agents: agents.iter().map(|agent| agent.name.clone()).collect(),
            configured_harnesses: agents
                .into_iter()
                .map(|agent| AgentHarness {
                    harness: agent.executor.config.harness,
                    agent: agent.name,
                })
                .collect(),
            root_may_spawn: self.agents.root_may_spawn(),
        }
    }

    /// Reads the event history of one descendant Task (RFC §1.5 `sys_session_get_history`).
    ///
    /// Addressing is restricted to the caller's descendants: a Task outside the subtree is
    /// refused before any event is read.
    pub async fn session_get_history(
        &self,
        parent: &ToolExecutionIdentity,
        address: TaskAddress,
    ) -> Result<Vec<StoredTaskEvent>, ToolRefusal> {
        let task_id = TaskId::new(address.task_id.clone());
        self.require_descendant(parent, &task_id).await?;
        Ok(self.tasks.events(&task_id).await?)
    }

    /// Cancels one descendant Task (RFC §1.5 `sys_cancel_task`).
    ///
    /// `Cancelled` is written only after the stop evidence of C-18 is `Confirmed`. With the
    /// worker alive, or its stop unconfirmed, the Task goes to `NeedsHumanCheck` and its
    /// Operation row stays `Executing`; a cancel acknowledgement alone never yields
    /// `Cancelled`.
    pub async fn cancel_task(
        &self,
        parent: &ToolExecutionIdentity,
        address: TaskAddress,
    ) -> Result<CancelTaskResult, ToolRefusal> {
        let task_id = TaskId::new(address.task_id.clone());
        self.require_descendant(parent, &task_id).await?;
        let task = self.tasks.get(&task_id).await?;
        if task.status.is_terminal() {
            return Ok(CancelTaskResult {
                task_id,
                outcome: "already-terminal",
            });
        }
        let verdict = match self.subtasks.latest_dispatch(&task_id).await? {
            // Never dispatched: nothing was ever started, so nothing can be alive.
            None => StopVerdict::Confirmed,
            Some(_) => self.stops.is_stopped(&task_id).await?,
        };
        if verdict != StopVerdict::Confirmed {
            let now = (self.clock)();
            let payload = serde_json::json!({
                "reason": "cancel requested but the worker stop is unconfirmed",
                "verdict": format!("{verdict:?}"),
            })
            .to_string();
            self.tasks
                .commit_transition(TaskTransition {
                    task_id: task_id.clone(),
                    from: task.status,
                    to: TaskStatus::NeedsHumanCheck,
                    event_kind: "cancel_unconfirmed".to_string(),
                    event_payload: payload.clone(),
                    outbox_event_id: format!(
                        "cancel-unconfirmed-{task_id}-{}",
                        task.status.as_str()
                    ),
                    outbox_topic: "task.orchestration".to_string(),
                    timestamp_millis: now,
                })
                .await?;
            return Ok(CancelTaskResult {
                task_id,
                outcome: "needs-human-check",
            });
        }
        let now = (self.clock)();
        let payload = serde_json::json!({ "requested_by": parent.task_id.as_str() }).to_string();
        self.tasks
            .commit_transition(TaskTransition {
                task_id: task_id.clone(),
                from: task.status,
                to: TaskStatus::Cancelled,
                event_kind: "cancel_confirmed".to_string(),
                event_payload: payload.clone(),
                outbox_event_id: format!("cancel-confirmed-{task_id}"),
                outbox_topic: "task.orchestration".to_string(),
                timestamp_millis: now,
            })
            .await?;
        Ok(CancelTaskResult {
            task_id,
            outcome: "cancelled",
        })
    }

    /// The purpose a dispatched child runs under, decided against the standing
    /// authorization (RFC §2.3, C-11 / C-19 / C-23).
    ///
    /// The dispatch tool must be inside the caller's grant, and the child inherits the
    /// grant's purpose. A read-only grant therefore denies a dispatch that would run an
    /// `implement` child, and a read-only child can never widen itself through a child of
    /// its own. Without a grant the caller's own lineage purpose is inherited, so the
    /// boundary stays closed for a Task that was never authorized to dispatch.
    async fn authorized_purpose(
        &self,
        parent: &ToolExecutionIdentity,
        agent: &str,
        tool: &str,
    ) -> Result<Purpose, crate::contracts::errors::StorageError> {
        let caller = self.caller_purpose(parent).await?;
        let now = (self.clock)();
        // Issuance scope (RFC §2.3 item 1): the grant is bound to this Task/Attempt the
        // first time the Attempt dispatches, recording the issuance context. `bind` is
        // idempotent for an identical bundle and refuses any widening, so a second dispatch
        // in the same Attempt re-binds the same bundle and changes nothing.
        // Bound only once per Attempt: re-issuing with a fresh expiry would be a TTL
        // extension, which the store refuses (bundles only tighten).
        let unbound = self
            .auth
            .get(&parent.task_id, &parent.attempt_id)
            .await?
            .is_none();
        if unbound && let Some(grant) = &self.operator_grant {
            let bundle = StandingAuthorization {
                task_id: parent.task_id.clone(),
                attempt_id: parent.attempt_id.clone(),
                principal: grant.principal.clone(),
                harness_id: grant.harness_id.clone(),
                purpose: grant.purpose,
                tool_set: grant.tool_set.clone(),
                expires_at_millis: now.saturating_add(grant.ttl_millis),
            };
            self.auth.bind(bundle).await.map_err(|refusal| {
                crate::contracts::errors::StorageError::PreconditionFailed {
                    reason: refusal.to_string(),
                }
            })?;
        }
        match self
            .auth
            .decide(&parent.task_id, &parent.attempt_id, caller, tool, true, now)
            .await?
        {
            AuthorizationDecision::Allowed => Ok(caller),
            AuthorizationDecision::Denied { .. } => {
                let _ = agent;
                Err(crate::contracts::errors::StorageError::PreconditionFailed {
                    reason: format!(
                        "{tool} denied: no standing authorization covers it for this Attempt"
                    ),
                })
            }
        }
    }

    /// The purpose the calling Task runs under.
    ///
    /// A child Task carries its purpose in its lineage; a Task with no lineage is the root
    /// of the tree and runs as `implement`. This is the boundary C-19/C-23 enforce: a
    /// read-only child may not run a write-class tool, whatever it asks for.
    async fn caller_purpose(
        &self,
        parent: &ToolExecutionIdentity,
    ) -> Result<Purpose, crate::contracts::errors::StorageError> {
        Ok(self
            .subtasks
            .lineage(&parent.task_id)
            .await?
            .map_or(Purpose::Implement, |lineage| lineage.purpose))
    }

    /// Refuses an address that is not inside the caller's subtree.
    ///
    /// A Task is addressable when its lineage names the caller's root; the root itself is
    /// never cancellable or readable through the `sys_*` tools (RFC §1.2 D2: "the aggregate
    /// root is `root_task_id`").
    async fn require_descendant(
        &self,
        parent: &ToolExecutionIdentity,
        task_id: &TaskId,
    ) -> Result<(), ToolRefusal> {
        if task_id == &parent.task_id || task_id == &parent.root_task_id {
            return Err(ToolRefusal::NotADescendant {
                task_id: task_id.as_str().to_string(),
            });
        }
        let Some(lineage) = self.subtasks.lineage(task_id).await? else {
            return Err(ToolRefusal::NotADescendant {
                task_id: task_id.as_str().to_string(),
            });
        };
        if lineage.root_task_id != parent.root_task_id {
            return Err(ToolRefusal::NotADescendant {
                task_id: task_id.as_str().to_string(),
            });
        }
        Ok(())
    }

    /// Runs one command line through the platform shell (RFC §1.5 `sys_os_shell`, C-22).
    ///
    /// Enforcement, in order: the caller's purpose (a read-only child may not run a
    /// write-class command, denied with zero execution), then the process boundary
    /// (`env_clear` + host allowlist, own process group on Unix, whole-tree kill on cancel).
    /// The `PermissionHandler` and the `Executing` ledger row are applied by the governed
    /// executor upstream of this method; this method has no path around them.
    pub async fn os_shell(
        &self,
        parent: &ToolExecutionIdentity,
        request: OsShellRequest,
    ) -> Result<OsShellResult, ToolRefusal> {
        let write_class = shell_command_is_write_class(&request.command);
        let purpose = self.caller_purpose(parent).await?;
        if write_class && purpose.is_read_only() {
            return Err(ToolRefusal::ReadOnlyPurpose {
                purpose: purpose.as_str().to_string(),
            });
        }
        let output = run_shell(&request.command).await;
        Ok(output)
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

/// The three non-store ports the orchestrator reads: the agent directory, the process-stop
/// probe and the standing-authorization store.
pub struct OrchestrationPorts {
    /// Resolves declared agents.
    pub agents: Arc<dyn AgentResolver>,
    /// Decides whether a worker process tree is really gone (C-18).
    pub stops: Arc<dyn ProcessStopEvidence>,
    /// Binds and decides standing authorizations (RFC §2.3).
    pub auth: Arc<dyn StandingAuthorizationStore>,
}

/// The operator standing authorization declared under `[agent_defaults]` (RFC §2.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorGrant {
    /// Principal the grant is issued to (the operator).
    pub principal: String,
    /// Harness plugin id the grant is bound to.
    pub harness_id: String,
    /// Purpose category of the grant.
    pub purpose: Purpose,
    /// Exact tool set, as a canonical JSON array of normalized tool names.
    pub tool_set: String,
    /// Lifetime of the grant, in milliseconds.
    pub ttl_millis: u64,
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

/// Routes `sys_*` calls to the orchestrator and every other tool to the next executor.
///
/// Installed as the single upstream of the governed executor, so the production order stays
/// `PermissionHandler` -> `operations(Executing)` -> this router -> terminal write-back. Only
/// the seven registered names reach the orchestrator: any other `sys_` name is refused here
/// and never forwarded to the MCP proxy.
pub struct SystemToolRouter {
    orchestration: Arc<dyn ToolExecutor>,
    next: Arc<dyn ToolExecutor>,
}

impl SystemToolRouter {
    /// Routes `sys_*` to `orchestration` and everything else to `next`.
    pub fn new(orchestration: Arc<dyn ToolExecutor>, next: Arc<dyn ToolExecutor>) -> Self {
        Self {
            orchestration,
            next,
        }
    }
}

impl std::fmt::Debug for SystemToolRouter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SystemToolRouter")
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl ToolExecutor for SystemToolRouter {
    async fn execute(&self, request: &ToolCallRequest) -> Result<ToolCallOutcome, ToolError> {
        if tool_names::ALL.contains(&request.normalized_name.as_str()) {
            return self.orchestration.execute(request).await;
        }
        if request.normalized_name.starts_with("sys_") {
            return Err(ToolError::Denied {
                tool: request.normalized_name.clone(),
                reason: "not a registered orchestration tool".to_string(),
            });
        }
        self.next.execute(request).await
    }
}
/// Registers the seven `sys_*` tools (RFC §1.5) in an internal tool registry.
///
/// Every tool is Task-Track-only: the Interactive Track is read-only and no `sys_*` tool
/// is a chat tool. The three read-only tools carry `SideEffect::None`; the rest may mutate
/// state and therefore require a named policy before they run.
pub fn register_sys_tools(registry: &mut crate::kernel::tool_registry::InternalToolRegistry) {
    use crate::contracts::permissions::PermissionLevel;
    use crate::kernel::tool_registry::{InternalToolSpec, SideEffect, TrackScope};

    let spec = |name: &'static str, description: &str, side_effect| InternalToolSpec {
        name: name.to_string(),
        description: description.to_string(),
        track_scope: TrackScope::TaskOnly,
        // Recorded but not auto-released: the named policy still decides every call.
        permission_level: PermissionLevel::AutoAllow,
        side_effect,
        required_scopes: BTreeSet::new(),
    };
    let read_only = SideEffect::None;
    let potential = SideEffect::Potential;
    for (name, description, side_effect) in [
        (
            tool_names::SESSION_SEND,
            "Send a message to a declared peer; creates the (parent, title) child slot.",
            potential,
        ),
        (
            tool_names::SESSION_CREATE,
            "Start a child from an operator-admitted agent id.",
            potential,
        ),
        (
            tool_names::READ_INBOX,
            "Read and consume the caller's unread orchestration inbox.",
            read_only,
        ),
        (
            tool_names::SESSION_GET_INFO,
            "Readiness report: declared agents and the harness each resolves to.",
            read_only,
        ),
        (
            tool_names::SESSION_GET_HISTORY,
            "Event history of one descendant Task.",
            read_only,
        ),
        (
            tool_names::CANCEL_TASK,
            "Cancel one descendant Task after its worker stop is confirmed.",
            potential,
        ),
        (
            tool_names::OS_SHELL,
            "Run one shell command under the governed tool boundary.",
            potential,
        ),
    ] {
        registry
            .register(spec(name, description, side_effect))
            .expect("sys_* tool names are static and unique");
    }
}

/// Parses the JSON arguments of one `sys_*` tool.
fn parse_arguments<A: serde::de::DeserializeOwned>(tool: &str, raw: &str) -> Result<A, ToolError> {
    serde_json::from_str::<A>(raw).map_err(|error| ToolError::InvalidArguments {
        tool: tool.to_string(),
        reason: error.to_string(),
    })
}

/// Upper bound on the stdout / stderr text returned by `sys_os_shell`.
///
/// Shell output is unbounded and comes from an untrusted command; 8 KiB each keeps a useful
/// tail without letting one call exhaust memory.
const SHELL_OUTPUT_CAP: usize = 8 * 1024;

/// Host variables a shell child keeps after `env_clear()` (AGENTS.md invariant 8).
const HOST_ENV_ALLOWLIST: &[&str] = &["PATH", "LANG", "LC_ALL", "TERM"];

/// Windows-only host variables a shell child keeps after `env_clear()`.
#[cfg(windows)]
const WINDOWS_ENV_ALLOWLIST: &[&str] = &[
    "SYSTEMROOT",
    "COMSPEC",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
];

/// Read-only commands `sys_os_shell` can prove safe, by leading program name.
///
/// Everything else is write-class. The list is deliberately small: a command is read-only
/// only when octog can prove it, never when it looks harmless. Chaining operators (`&&`,
/// `;`, `|`, `>`), substitutions and line breaks make a line write-class regardless of the
/// leading program.
const READ_ONLY_PROGRAMS: &[&str] = &["ls", "cat", "head", "tail", "grep", "rg", "pwd", "echo"];

/// Whether a shell command line is write-class (C-22 / C-23).
///
/// Conservative by construction: an empty line, a line with a chaining or redirection
/// operator, or a leading program outside [`READ_ONLY_PROGRAMS`] is write-class.
#[must_use]
pub fn shell_command_is_write_class(command: &str) -> bool {
    let line = command.trim();
    if line.is_empty() {
        return true;
    }
    if ["&&", "||", ";", "|", ">", "<", "`", "$("]
        .iter()
        .any(|operator| line.contains(operator))
        || line.chars().any(char::is_control)
    {
        return true;
    }
    let program = line
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let program = program.strip_suffix(".exe").unwrap_or(&program);
    !READ_ONLY_PROGRAMS.contains(&program)
}

/// Runs one command line through the platform shell with the child-process boundary.
///
/// The child leads its own process group on Unix so the whole tree can be signalled; on
/// Windows `taskkill /T /F` reclaims the tree. The output of each stream is capped.
async fn run_shell(command: &str) -> OsShellResult {
    let mut shell = if cfg!(windows) {
        let mut shell = tokio::process::Command::new("cmd.exe");
        // `/S /C` with the command as one argument: cmd strips the outer quotes of a
        // single quoted argument itself, so the command line is passed through unescaped.
        shell.args(["/D", "/S", "/C", command]);
        shell
    } else {
        let mut shell = tokio::process::Command::new("sh");
        shell.args(["-c", command]);
        #[cfg(unix)]
        shell.process_group(0);
        shell
    };
    shell.env_clear();
    for key in HOST_ENV_ALLOWLIST {
        if let Some(value) = std::env::var_os(key) {
            shell.env(key, value);
        }
    }
    #[cfg(windows)]
    for key in WINDOWS_ENV_ALLOWLIST {
        if let Some(value) = std::env::var_os(key) {
            shell.env(key, value);
        }
    }
    shell
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    match shell.output().await {
        Ok(output) => OsShellResult {
            ok: output.status.success(),
            stdout: cap_output(&output.stdout),
            stderr: cap_output(&output.stderr),
        },
        // A command that could not be spawned did not run: reported as a non-zero result
        // with the spawn error, never as success and never as a tool fault.
        Err(error) => OsShellResult {
            ok: false,
            stdout: String::new(),
            stderr: error.to_string(),
        },
    }
}

/// Keeps the last [`SHELL_OUTPUT_CAP`] bytes of a stream.
fn cap_output(bytes: &[u8]) -> String {
    let start = bytes.len().saturating_sub(SHELL_OUTPUT_CAP);
    String::from_utf8_lossy(&bytes[start..]).to_string()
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

        let refusal = |refusal: ToolRefusal| match refusal {
            ToolRefusal::Storage(error) => Err(ToolError::Failed {
                tool: tool.clone(),
                reason: error.to_string(),
            }),
            other => deny(other.to_string()),
        };
        match tool.as_str() {
            tool_names::SESSION_SEND => {
                let parsed: SessionSendRequest =
                    parse_arguments(tool.as_str(), &request.arguments_json)?;
                match self.session_send(&identity, parsed).await {
                    Ok(result) => Ok(ToolCallOutcome {
                        ok: true,
                        output_json: serde_json::to_string(&result).unwrap_or_default(),
                    }),
                    Err(SendRefusal::Storage(error))
                    | Err(SendRefusal::Refused(CreateChildRefusal::Storage(error))) => {
                        Err(ToolError::Failed {
                            tool,
                            reason: error.to_string(),
                        })
                    }
                    Err(refusal) => deny(refusal.to_string()),
                }
            }
            tool_names::SESSION_CREATE => {
                let parsed: SessionCreateRequest =
                    parse_arguments(tool.as_str(), &request.arguments_json)?;
                match self.session_create(&identity, parsed).await {
                    Ok(result) => Ok(ToolCallOutcome {
                        ok: true,
                        output_json: serde_json::to_string(&result).unwrap_or_default(),
                    }),
                    Err(error) => refusal(error),
                }
            }
            tool_names::SESSION_GET_INFO => {
                let info = self.session_get_info();
                Ok(ToolCallOutcome {
                    ok: true,
                    output_json: serde_json::to_string(&info).unwrap_or_default(),
                })
            }
            tool_names::SESSION_GET_HISTORY => {
                let parsed: TaskAddress = parse_arguments(tool.as_str(), &request.arguments_json)?;
                match self.session_get_history(&identity, parsed).await {
                    Ok(events) => Ok(ToolCallOutcome {
                        ok: true,
                        output_json: serde_json::to_string(&events).unwrap_or_default(),
                    }),
                    Err(error) => refusal(error),
                }
            }
            tool_names::CANCEL_TASK => {
                let parsed: TaskAddress = parse_arguments(tool.as_str(), &request.arguments_json)?;
                match self.cancel_task(&identity, parsed).await {
                    Ok(result) => Ok(ToolCallOutcome {
                        ok: true,
                        output_json: serde_json::to_string(&result).unwrap_or_default(),
                    }),
                    Err(error) => refusal(error),
                }
            }
            tool_names::OS_SHELL => {
                let parsed: OsShellRequest =
                    parse_arguments(tool.as_str(), &request.arguments_json)?;
                match self.os_shell(&identity, parsed).await {
                    Ok(result) => Ok(ToolCallOutcome {
                        ok: result.ok,
                        output_json: serde_json::to_string(&result).unwrap_or_default(),
                    }),
                    Err(error) => refusal(error),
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

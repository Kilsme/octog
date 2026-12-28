// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! ACP `SessionUpdate` to [`AgentEvent`] mapping (spec §4.1, RFC 0012 §4.6).
//!
//! Adapters translate; they never pass protocol types on. Updates that have no `AgentEvent`
//! counterpart are dropped here and counted at debug level, so adding one to the protocol does not
//! require a contract change to keep compiling.

use agent_client_protocol::v1::schema::{ContentBlock, SessionUpdate, ToolCallStatus};

use crate::contracts::events::AgentEvent;
use crate::kernel::tool_name::normalize_tool_call;

/// What one protocol update means for this Runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Mapped {
    /// A unified event to publish.
    Event(AgentEvent),
    /// A tool call whose name could not be normalized; the caller must audit-log and never
    /// authorize it.
    InvalidToolName,
    /// An update with no `AgentEvent` counterpart, with the reason for the log.
    Ignored(&'static str),
}

/// Maps one update for `session_id`.
pub(super) fn map_update(update: &SessionUpdate) -> Mapped {
    match update {
        SessionUpdate::AgentMessageChunk(chunk) => match text_of(chunk) {
            Some(text) => Mapped::Event(AgentEvent::TextDelta { text }),
            None => Mapped::Ignored("non-text agent message chunk"),
        },
        SessionUpdate::AgentThoughtChunk(chunk) => match text_of(chunk) {
            Some(text) => Mapped::Event(AgentEvent::ThoughtDelta { text }),
            None => Mapped::Ignored("non-text thought chunk"),
        },
        SessionUpdate::ToolCall(call) => {
            let raw_input = call
                .raw_input
                .as_ref()
                .map(std::string::ToString::to_string);
            match normalize_tool_call(call.name.as_deref(), raw_input.as_deref()) {
                Ok(tool) if !tool.name.trim().is_empty() => {
                    Mapped::Event(AgentEvent::ToolStarted {
                        call_id: call.tool_call_id.to_string(),
                        normalized_name: tool.name,
                    })
                }
                _ => Mapped::InvalidToolName,
            }
        }
        SessionUpdate::ToolCallUpdate(update) => match update.fields.status {
            Some(ToolCallStatus::Completed) => Mapped::Event(AgentEvent::ToolCompleted {
                call_id: update.tool_call_id.to_string(),
                ok: true,
            }),
            Some(ToolCallStatus::Failed) => Mapped::Event(AgentEvent::ToolCompleted {
                call_id: update.tool_call_id.to_string(),
                ok: false,
            }),
            _ => Mapped::Ignored("tool call update without a terminal status"),
        },
        SessionUpdate::UserMessageChunk(_) => Mapped::Ignored("user message chunk"),
        SessionUpdate::Plan(_) | SessionUpdate::PlanUpdate(_) | SessionUpdate::PlanRemoved(_) => {
            Mapped::Ignored("plan update")
        }
        SessionUpdate::AvailableCommandsUpdate(_) => Mapped::Ignored("available commands update"),
        SessionUpdate::CurrentModeUpdate(_) => Mapped::Ignored("mode update"),
        SessionUpdate::ConfigOptionUpdate(_) => Mapped::Ignored("config option update"),
        SessionUpdate::SessionInfoUpdate(_) => Mapped::Ignored("session info update"),
        SessionUpdate::UsageUpdate(_) => Mapped::Ignored("usage update"),
        _ => Mapped::Ignored("unmapped session update"),
    }
}

/// Extracts the text of a content chunk, or `None` when it carries another medium.
fn text_of(chunk: &agent_client_protocol::v1::schema::ContentChunk) -> Option<String> {
    match &chunk.content {
        ContentBlock::Text(text) => Some(text.text.clone()),
        _ => None,
    }
}

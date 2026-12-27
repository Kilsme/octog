// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Strongly typed Task API protocol contract.
//!
//! Every Task request and response body is defined here and reused by all routes. Keep the v1
//! schema in sync with these DTOs and the task manager’s input validation.

use serde::{Deserialize, Serialize};
use serde_json::json;

/// Protocol version of the Task API.
pub const API_VERSION: &str = "1";

/// Machine-readable JSON Schema describing the Task API payload contract.
/// Both request definitions reference the root properties so their bounds stay in sync.
/// Exclude whitespace explicitly because some validators match '$' before a final newline.
pub const TASK_API_SCHEMA: &str = r##"{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "title": "Octog Task API",
  "type": "object",
  "properties": {
    "api_version": {"const": "1"},
    "task_id": {"type": "string", "pattern": "^[A-Za-z0-9][A-Za-z0-9._-]{0,254}$", "not": {"pattern": "__|\\s"}},
    "created_at_millis": {"type": "integer", "minimum": 1, "maximum": 9223372036854775807},
    "cancelled_at_millis": {"type": "integer", "minimum": 1, "maximum": 9223372036854775807},
    "status": {"enum": ["created", "queued", "running", "waiting_approval", "waiting_children", "needs_human_check", "completed", "failed", "cancelled"]},
    "updated_at_millis": {"type": "integer", "minimum": 1, "maximum": 9223372036854775807},
    "error": {"enum": ["invalid_json", "invalid_task_request", "task_not_found", "task_conflict", "task_service_unavailable", "invalid_inbox_request", "inbox_not_found", "inbox_conflict", "inbox_service_unavailable", "not_found"]},
    "intent_id": {"type": "string", "pattern": "^notice-intent-[0-9a-f]{64}$"},
    "topic_id": {"type": "string"},
    "urgency": {"enum": ["normal", "urgent"]},
    "headline": {"type": "string", "maxLength": 512},
    "reason": {"enum": ["cooldown", "below_threshold", "no_channel", "too_large"]},
    "state": {"enum": ["inbox", "closed"]}
  },
  "$defs": {
    "create_request": {
      "type": "object",
      "required": ["task_id", "created_at_millis"],
      "properties": {
        "task_id": {"$ref": "#/properties/task_id"},
        "created_at_millis": {"$ref": "#/properties/created_at_millis"}
      }
    },
    "cancel_request": {
      "type": "object",
      "required": ["cancelled_at_millis"],
      "properties": {
        "cancelled_at_millis": {"$ref": "#/properties/cancelled_at_millis"}
      }
    },
    "task_response": {"required": ["task_id", "status", "created_at_millis", "updated_at_millis"]},
    "error_response": {"required": ["error"]},
    "inbox_entry": {"required": ["intent_id", "topic_id", "urgency", "headline", "reason", "state", "created_at_millis"]},
    "inbox_page": {"required": ["items", "next"]}
  }
}"##;

/// Request body for creating a Task.
#[derive(Debug, Deserialize)]
pub struct CreateTaskRequestDto {
    /// External persistent identifier.
    pub task_id: String,
    /// Event timestamp supplied by the caller; it never decides concurrent state transitions.
    pub created_at_millis: u64,
}

/// Request body for cancelling a Task.
#[derive(Debug, Deserialize)]
pub struct CancelTaskRequestDto {
    /// Event timestamp supplied by the caller; it never decides concurrent state transitions.
    pub cancelled_at_millis: u64,
}

/// Task representation returned by the protocol boundary.
#[derive(Debug, Serialize)]
pub struct TaskResponseDto {
    /// External persistent identifier.
    pub task_id: String,
    /// Stable Task state name.
    pub status: String,
    /// Creation timestamp in epoch milliseconds.
    pub created_at_millis: u64,
    /// Last transition timestamp in epoch milliseconds.
    pub updated_at_millis: u64,
}

/// Stable protocol error body.
#[derive(Debug, Serialize)]
pub struct ErrorResponseDto {
    /// Stable machine-readable error code.
    pub error: &'static str,
}

/// Versioned Task API schema response.
#[derive(Debug, Serialize)]
pub struct SchemaResponseDto {
    /// API protocol version.
    pub api_version: &'static str,
    /// JSON Schema document.
    pub schema: serde_json::Value,
}

impl SchemaResponseDto {
    /// Builds the schema response from the single typed protocol schema.
    pub fn new() -> Self {
        Self {
            api_version: API_VERSION,
            schema: serde_json::from_str(TASK_API_SCHEMA).expect("task API schema is valid JSON"),
        }
    }
}

impl Default for SchemaResponseDto {
    fn default() -> Self {
        Self::new()
    }
}

/// Returns the machine-readable schema document.
pub fn task_api_schema() -> serde_json::Value {
    json!(SchemaResponseDto::new())
}

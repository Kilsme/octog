// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 7 observability acceptance tests.

use octog::contracts::models::TaskStatus;
use octog::contracts::monitoring::{
    EngineStatusSummary, ResourceLeaseStatus, RuntimeQueueSummary, RuntimeRecentError,
    RuntimeSnapshot, TaskStatusCount, TaskStatusSummary,
};
use octog::runtime::observability::{
    StructuredEvent, export_audit, export_metrics, sanitize_label,
};

fn snapshot() -> RuntimeSnapshot {
    RuntimeSnapshot {
        tasks: TaskStatusSummary {
            counts: vec![
                TaskStatusCount {
                    status: TaskStatus::Created,
                    count: 2,
                },
                TaskStatusCount {
                    status: TaskStatus::Running,
                    count: 1,
                },
            ],
            current_task_id: Some("current".to_string()),
            recent_failed_task_id: None,
            recent_failed_at_millis: None,
        },
        queue: RuntimeQueueSummary {
            pending_submissions: 1,
            queued: 2,
            running: 3,
            held_resources: 4,
            capacity: [6, 3, 1],
        },
        engines: EngineStatusSummary {
            registered: vec!["acp:codex".to_string()],
            preferred: vec!["acp:codex".to_string()],
            fallback: vec!["acp:claude-code".to_string()],
        },
        resources: vec![ResourceLeaseStatus {
            key: "resource:path".to_string(),
            owner_task_id: "task".to_string(),
            owner_attempt_id: "attempt".to_string(),
            expires_at_millis: 10,
        }],
        recent_error: Some(RuntimeRecentError {
            source: "task".to_string(),
            kind: "failed".to_string(),
            message: "engine unavailable".to_string(),
            observed_at_millis: 9,
        }),
    }
}

#[test]
fn a02_and_a03_metrics_export_is_deterministic_and_complete() {
    let exported = export_metrics(&snapshot());
    assert!(exported.contains(r#"octog_tasks_total{status="created"} 2"#));
    assert!(exported.contains(r#"octog_tasks_total{status="running"} 1"#));
    assert!(exported.contains("octog_queue_pending_submissions 1"));
    assert!(exported.contains("octog_queue_queued 2"));
    assert!(exported.contains("octog_queue_running 3"));
    assert!(exported.contains("octog_resources_held 4"));
    assert!(exported.contains(r#"octog_queue_capacity{tier="0"} 6"#));
    assert!(exported.contains(r#"octog_engines_registered{engine="acp:codex"} 1"#));
    assert!(exported.contains(r#"octog_engines_preferred{engine="acp:codex"} 1"#));
    assert!(exported.contains(r#"octog_engines_fallback{engine="acp:claude-code"} 1"#));
    assert_eq!(exported, export_metrics(&snapshot()));
}

#[test]
fn a01_engine_labels_are_escaped_and_unique() {
    let mut snap = snapshot();
    snap.engines.preferred = vec![
        "llm:openai".to_string(),
        "llm:openai".to_string(),
        "llm:foo\"bar\\baz\noctog_resources_held 99".to_string(),
    ];
    let exported = export_metrics(&snap);

    assert_eq!(
        exported
            .lines()
            .filter(|line| line.starts_with("octog_engines_preferred{"))
            .count(),
        2,
        "a duplicated Track id must be exported once: {exported}"
    );
    assert_eq!(
        exported
            .lines()
            .filter(|line| *line == r#"octog_engines_preferred{engine="llm:openai"} 1"#)
            .count(),
        1
    );
    assert!(
        exported.contains(
            r#"octog_engines_preferred{engine="llm:foo\"bar\\baz\noctog_resources_held 99"} 1"#
        ),
        "quotes, backslashes and newlines must stay inside the label: {exported}"
    );
    assert!(
        !exported
            .lines()
            .any(|line| line.starts_with("octog_resources_held 99")),
        "an Engine id must not inject another exposition line: {exported}"
    );
    assert!(exported.ends_with('\n'));
}

#[test]
fn a01_audit_export_uses_stable_fields() {
    let event = StructuredEvent::new("task_cancelled", "succeeded");
    assert_eq!(
        export_audit(&event, Some("task-1")),
        r#"event="task_cancelled" outcome="succeeded" task_id="task-1""#
    );
    assert_eq!(
        export_audit(&event, None),
        r#"event="task_cancelled" outcome="succeeded" task_id="none""#
    );
}

#[test]
fn a01_labels_are_escaped_and_cannot_terminate_the_export() {
    let sanitized = sanitize_label("task\"\\line\n");
    assert_eq!(sanitized, "task\\\"\\\\line\\n");
    let exported = export_audit(
        &StructuredEvent::new("task_cancelled", "succeeded"),
        Some(&sanitized),
    );
    assert_eq!(exported.matches('"').count(), 7);
}

#[test]
fn a01_sensitive_runtime_content_is_not_exported() {
    let exported = export_metrics(&snapshot());
    assert!(!exported.contains("current"));
    assert!(!exported.contains("resource:path"));
    assert!(!exported.contains("engine unavailable"));
    assert!(!exported.contains("task-1"));
}

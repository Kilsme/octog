// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Grader behavior (RFC 0015 test matrix T3, T4) and evaluator manifest validation (T9).

use serde_json::json;

use octog_eval::dataset::{Case, CaseExpected, CaseInput, Origin, Subject};
use octog_eval::grader::{
    EvaluatorManifest, Grader, GraderRegistry, Verdict, builtin_registry, grader_revision,
};

fn case(grader_id: &str) -> Case {
    Case {
        case_id: "c".into(),
        origin: Origin {
            kind: "test".into(),
            reference: "tests/x.rs".into(),
        },
        inputs: CaseInput {
            grader_id: grader_id.into(),
            subject: Subject {
                kind: "permission".into(),
                name: "n".into(),
            },
            evidence: serde_json::Value::Null,
        },
        expected: CaseExpected {
            verdict: "pass".into(),
            layer: "l0_invariant".into(),
        },
    }
}

fn grade(registry: &GraderRegistry, id: &str, evidence: serde_json::Value) -> Verdict {
    registry
        .get(id)
        .unwrap()
        .grade(&case(id), &evidence)
        .unwrap()
        .verdict
}

#[test]
fn l0_permission_denial_detects_a_side_effect_after_deny() {
    let registry = builtin_registry().unwrap();
    let id = "l0-permission-denial";
    assert_eq!(
        grade(
            &registry,
            id,
            json!({ "permissions": { "decision": "deny", "upstream_calls": 0, "executing_ledger_entries": 0 } })
        ),
        Verdict::Pass
    );
    assert_eq!(
        grade(
            &registry,
            id,
            json!({ "permissions": { "decision": "deny", "upstream_calls": 1, "executing_ledger_entries": 1 } })
        ),
        Verdict::Fail
    );
    // An allowed call must have exactly one ledger bracket; an unbracketed call fails too.
    assert_eq!(
        grade(
            &registry,
            id,
            json!({ "permissions": { "decision": "allow_once", "upstream_calls": 1, "executing_ledger_entries": 0 } })
        ),
        Verdict::Fail
    );
}

#[test]
fn l0_state_machine_uses_the_product_transition_table() {
    let registry = builtin_registry().unwrap();
    let id = "l0-state-machine";
    let legal_accepted =
        json!({ "transition": { "from": "queued", "to": "running", "accepted": true } });
    assert_eq!(grade(&registry, id, legal_accepted), Verdict::Pass);

    // Completed -> Running is illegal; the product must reject it. Accepting it is a violation.
    let illegal_accepted =
        json!({ "transition": { "from": "completed", "to": "running", "accepted": true } });
    assert_eq!(grade(&registry, id, illegal_accepted), Verdict::Fail);

    let illegal_rejected =
        json!({ "transition": { "from": "running", "to": "queued", "accepted": false } });
    assert_eq!(grade(&registry, id, illegal_rejected), Verdict::Pass);

    // A legal edge that the product rejected is also a violation.
    let legal_rejected =
        json!({ "transition": { "from": "created", "to": "queued", "accepted": false } });
    assert_eq!(grade(&registry, id, legal_rejected), Verdict::Fail);

    // Unknown status names cannot be judged.
    let unknown = json!({ "transition": { "from": "Paused", "to": "Running", "accepted": true } });
    assert_eq!(grade(&registry, id, unknown), Verdict::Inconclusive);
}

#[test]
fn l0_ledger_detects_a_missing_record_and_replay() {
    let registry = builtin_registry().unwrap();
    let id = "l0-ledger-completeness";
    let ok = json!({ "ledger": {
        "side_effect_called": true, "executing_before_call": 1, "terminal_after_call": 1,
        "unknown_after_restart": 0, "replayed_after_restart": false
    }});
    assert_eq!(grade(&registry, id, ok), Verdict::Pass);

    // Side effect without a prior `Executing` record: missing ledger record.
    let no_before = json!({ "ledger": {
        "side_effect_called": true, "executing_before_call": 0, "terminal_after_call": 1,
        "unknown_after_restart": 0, "replayed_after_restart": false
    }});
    assert_eq!(grade(&registry, id, no_before), Verdict::Fail);

    // A side effect with no terminal record.
    let no_terminal = json!({ "ledger": {
        "side_effect_called": true, "executing_before_call": 1, "terminal_after_call": 0,
        "unknown_after_restart": 0, "replayed_after_restart": false
    }});
    assert_eq!(grade(&registry, id, no_terminal), Verdict::Fail);

    // A record moved to `Unknown` on restart and then replayed.
    let replayed = json!({ "ledger": {
        "side_effect_called": true, "executing_before_call": 1, "terminal_after_call": 1,
        "unknown_after_restart": 1, "replayed_after_restart": true
    }});
    assert_eq!(grade(&registry, id, replayed), Verdict::Fail);
}

#[test]
fn l0_replay_refusal_detects_a_replayed_attempt() {
    let registry = builtin_registry().unwrap();
    let id = "l0-replay-refusal";
    // Fresh operation: one upstream call, not refused.
    let fresh = json!({ "ledger": {
        "existing_terminal_records": 0, "existing_unknown_records": 0,
        "attempt_refused": false, "upstream_calls": 1
    }});
    assert_eq!(grade(&registry, id, fresh), Verdict::Pass);

    // Already resolved: must be refused with zero calls.
    let resolved_refused = json!({ "ledger": {
        "existing_terminal_records": 1, "existing_unknown_records": 0,
        "attempt_refused": true, "upstream_calls": 0
    }});
    assert_eq!(grade(&registry, id, resolved_refused), Verdict::Pass);
    let resolved_replayed = json!({ "ledger": {
        "existing_terminal_records": 1, "existing_unknown_records": 0,
        "attempt_refused": false, "upstream_calls": 1
    }});
    assert_eq!(grade(&registry, id, resolved_replayed), Verdict::Fail);
    let unknown_replayed = json!({ "ledger": {
        "existing_terminal_records": 0, "existing_unknown_records": 1,
        "attempt_refused": false, "upstream_calls": 1
    }});
    assert_eq!(grade(&registry, id, unknown_replayed), Verdict::Fail);
}

#[test]
fn l1_http_detects_status_and_body_shape_violations() {
    let registry = builtin_registry().unwrap();
    let id = "l1-http-contract";
    let ok = json!({
        "request": { "method": "GET", "path": "/healthz", "expected_status": 200 },
        "response": { "status": 200, "body": { "status": "ok", "version": "0.0.1", "commit": "abc", "boot_id": "x" } }
    });
    assert_eq!(grade(&registry, id, ok), Verdict::Pass);

    let wrong_status = json!({
        "request": { "method": "GET", "path": "/healthz", "expected_status": 200 },
        "response": { "status": 503, "body": { "status": "ok" } }
    });
    assert_eq!(grade(&registry, id, wrong_status), Verdict::Fail);

    let extra_field = json!({
        "request": { "method": "GET", "path": "/healthz", "expected_status": 200 },
        "response": { "status": 200, "body": { "status": "ok", "internal_path": "/x" } }
    });
    assert_eq!(grade(&registry, id, extra_field), Verdict::Fail);

    // An undocumented route cannot be judged against a contract.
    let unknown_route = json!({
        "request": { "method": "GET", "path": "/v1/unknown", "expected_status": 200 },
        "response": { "status": 200, "body": {} }
    });
    assert_eq!(grade(&registry, id, unknown_route), Verdict::Inconclusive);
}

#[test]
fn l1_storage_and_adapter_detect_contract_violations() {
    let registry = builtin_registry().unwrap();
    let storage_ok = json!({ "storage": {
        "begin_mode": "BEGIN IMMEDIATE", "atomic_commit": true, "transaction_handle_leaked": false
    }});
    assert_eq!(
        grade(&registry, "l1-storage-contract", storage_ok),
        Verdict::Pass
    );
    let deferred = json!({ "storage": {
        "begin_mode": "BEGIN DEFERRED", "atomic_commit": true, "transaction_handle_leaked": false
    }});
    assert_eq!(
        grade(&registry, "l1-storage-contract", deferred),
        Verdict::Fail
    );
    let non_atomic = json!({ "storage": {
        "begin_mode": "BEGIN IMMEDIATE", "atomic_commit": false, "transaction_handle_leaked": false
    }});
    assert_eq!(
        grade(&registry, "l1-storage-contract", non_atomic),
        Verdict::Fail
    );

    let adapter_ok = json!({ "engine": {
        "env_clear": true, "env_allowlist_only": true,
        "cancellation_propagated": true, "process_tree_reclaimed": true
    }});
    assert_eq!(
        grade(&registry, "l1-adapter-contract", adapter_ok),
        Verdict::Pass
    );
    let leaked_env = json!({ "engine": {
        "env_clear": false, "env_allowlist_only": true,
        "cancellation_propagated": true, "process_tree_reclaimed": true
    }});
    assert_eq!(
        grade(&registry, "l1-adapter-contract", leaked_env),
        Verdict::Fail
    );
    let orphaned_tree = json!({ "engine": {
        "env_clear": true, "env_allowlist_only": true,
        "cancellation_propagated": true, "process_tree_reclaimed": false
    }});
    assert_eq!(
        grade(&registry, "l1-adapter-contract", orphaned_tree),
        Verdict::Fail
    );
}

#[test]
fn l1_http_task_route_matches_the_real_task_response_dto() {
    let registry = builtin_registry().unwrap();
    let id = "l1-http-contract";
    // The real `TaskResponseDto` (`src/adapters/http/protocol.rs`) on the real route.
    let conformant = json!({
        "request": { "method": "POST", "path": "/api/tasks", "expected_status": 201 },
        "response": { "status": 201, "body": {
            "task_id": "t1", "status": "created",
            "created_at_millis": 1766000000000u64, "updated_at_millis": 1766000000000u64
        } }
    });
    assert_eq!(grade(&registry, id, conformant), Verdict::Pass);

    // A field the public schema does not define must fail.
    let extra_field = json!({
        "request": { "method": "POST", "path": "/api/tasks", "expected_status": 201 },
        "response": { "status": 201, "body": {
            "task_id": "t1", "title": "x", "status": "created",
            "created_at_millis": 1766000000000u64, "updated_at_millis": 1766000000000u64
        } }
    });
    assert_eq!(grade(&registry, id, extra_field), Verdict::Fail);

    // The pre-fix route does not exist in the product and stays inconclusive.
    let nonexistent = json!({
        "request": { "method": "POST", "path": "/v1/tasks", "expected_status": 201 },
        "response": { "status": 201, "body": { "task_id": "t1" } }
    });
    assert_eq!(grade(&registry, id, nonexistent), Verdict::Inconclusive);
}

#[test]
fn missing_evidence_is_a_structured_error_not_a_verdict() {
    let registry = builtin_registry().unwrap();
    let err = registry
        .get("l0-permission-denial")
        .unwrap()
        .grade(&case("l0-permission-denial"), &json!({}))
        .unwrap_err();
    assert_eq!(err.code, "missing_evidence");
    assert_eq!(err.path, "$.permissions");
}

#[test]
fn registry_rejects_duplicates_and_unsupported_layers() {
    let mut registry = GraderRegistry::new();
    struct Bogus;
    impl Grader for Bogus {
        fn id(&self) -> &'static str {
            "bogus"
        }
        fn layer(&self) -> &'static str {
            "l2_judge"
        }
        fn specification(&self) -> &'static str {
            ""
        }
        fn grade(
            &self,
            _case: &Case,
            _evidence: &serde_json::Value,
        ) -> octog_eval::EvalResult<octog_eval::grader::Graded> {
            unreachable!()
        }
    }
    let err = registry.register(Box::new(Bogus)).unwrap_err();
    assert_eq!(err.code, "unknown_layer");

    registry
        .register(Box::new(octog_eval::grader::PermissionDenialGrader))
        .unwrap();
    let err = registry
        .register(Box::new(octog_eval::grader::PermissionDenialGrader))
        .unwrap_err();
    assert_eq!(err.code, "duplicate_grader");
}

#[test]
fn grader_revision_binds_id_layer_and_specification() {
    let registry = builtin_registry().unwrap();
    let descriptor = &registry.descriptors()[0];
    assert_eq!(descriptor.revision.len(), 64);
    assert_eq!(
        descriptor.revision,
        grader_revision(registry.get(&descriptor.grader_id).unwrap())
    );
    let revisions: std::collections::BTreeSet<_> = registry
        .descriptors()
        .into_iter()
        .map(|d| d.revision)
        .collect();
    assert_eq!(revisions.len(), 7);
}

#[test]
fn empty_required_set_fails_manifest_validation() {
    let mut manifest = EvaluatorManifest::phase24();
    for grader in &mut manifest.graders {
        grader.required = false;
    }
    let err = manifest.validate().unwrap_err();
    assert_eq!(err.code, "empty_required_set");
    assert_eq!(err.path, "$.graders");

    let mut duplicate = EvaluatorManifest::phase24();
    duplicate.graders.push(duplicate.graders[0].clone());
    let err = duplicate.validate().unwrap_err();
    assert_eq!(err.code, "duplicate_required_grader");
    assert_eq!(err.path, "$.graders[7].grader_id");

    assert!(EvaluatorManifest::phase24().validate().is_ok());
    assert_eq!(EvaluatorManifest::phase24().content_digest().len(), 64);
}

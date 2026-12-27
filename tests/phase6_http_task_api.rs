// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 6 Task HTTP API acceptance tests.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use octog::adapters::http::{ProcessIdentity, service_router};
use octog::bootstrap::{Config, build_persistent};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

async fn app() -> (axum::Router, TempDir) {
    let temp = TempDir::new().expect("temporary directory");
    let (composition, _publisher) = build_persistent(&Config::new(temp.path()))
        .await
        .expect("build persistent task service");
    (
        service_router(
            Arc::new(composition.task_manager().unwrap().clone()),
            composition.health().unwrap().clone(),
            ProcessIdentity {
                version: "test",
                commit: "unknown",
                boot_id: "0123456789abcdef0123456789abcdef",
            },
        ),
        temp,
    )
}

async fn send(app: axum::Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.oneshot(request).await.expect("dispatch request");
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("read response body")
        .to_bytes();
    let value = serde_json::from_slice(&body).expect("decode response body");
    (status, value)
}

fn json_request(method: &str, uri: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("build request")
}

#[tokio::test]
async fn a01_valid_task_operations_delegate_to_runtime() {
    let (app, _temp) = app().await;
    let create = send(
        app.clone(),
        json_request(
            "POST",
            "/api/tasks",
            json!({ "task_id": "task-1", "created_at_millis": 100 }),
        ),
    )
    .await;
    assert_eq!(create.0, StatusCode::CREATED);
    assert_eq!(
        create.1,
        json!({ "task_id": "task-1", "status": "created", "created_at_millis": 100, "updated_at_millis": 100 })
    );

    let list = send(
        app.clone(),
        Request::get("/api/tasks").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(list.0, StatusCode::OK);
    assert_eq!(list.1, json!([create.1]));

    let get = send(
        app.clone(),
        Request::get("/api/tasks/task-1")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(get.0, StatusCode::OK);
    assert_eq!(get.1, create.1);

    let cancel = send(
        app,
        json_request(
            "POST",
            "/api/tasks/task-1/cancel",
            json!({ "cancelled_at_millis": 110 }),
        ),
    )
    .await;
    assert_eq!(cancel.0, StatusCode::OK);
    assert_eq!(cancel.1["status"], "cancelled");
}

#[tokio::test]
async fn a02_invalid_input_returns_stable_4xx_body() {
    let (app, _temp) = app().await;
    let response = send(
        app,
        json_request(
            "POST",
            "/api/tasks",
            json!({ "task_id": "", "created_at_millis": 0 }),
        ),
    )
    .await;
    assert_eq!(response.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(response.1, json!({ "error": "invalid_task_request" }));
}

#[tokio::test]
async fn a02_invalid_json_returns_stable_4xx_body() {
    let (app, _temp) = app().await;
    let response = send(
        app,
        Request::post("/api/tasks")
            .header("content-type", "application/json")
            .body(Body::from("{"))
            .unwrap(),
    )
    .await;
    assert_eq!(response.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(response.1, json!({ "error": "invalid_json" }));
}

#[tokio::test]
async fn a03_domain_errors_map_without_leaking_internals() {
    let (app, _temp) = app().await;
    send(
        app.clone(),
        json_request(
            "POST",
            "/api/tasks",
            json!({ "task_id": "task-1", "created_at_millis": 100 }),
        ),
    )
    .await;

    let duplicate = send(
        app.clone(),
        json_request(
            "POST",
            "/api/tasks",
            json!({ "task_id": "task-1", "created_at_millis": 101 }),
        ),
    )
    .await;
    assert_eq!(duplicate.0, StatusCode::CONFLICT);
    assert_eq!(duplicate.1, json!({ "error": "task_conflict" }));

    let missing = send(
        app,
        Request::get("/api/tasks/missing")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);
    assert_eq!(missing.1, json!({ "error": "task_not_found" }));
}

#[tokio::test]
async fn a03_illegal_transition_maps_to_422() {
    let (app, _temp) = app().await;
    send(
        app.clone(),
        json_request(
            "POST",
            "/api/tasks",
            json!({ "task_id": "task-1", "created_at_millis": 100 }),
        ),
    )
    .await;
    send(
        app.clone(),
        json_request(
            "POST",
            "/api/tasks/task-1/cancel",
            json!({ "cancelled_at_millis": 110 }),
        ),
    )
    .await;

    let illegal = send(
        app,
        json_request(
            "POST",
            "/api/tasks/task-1/cancel",
            json!({ "cancelled_at_millis": 120 }),
        ),
    )
    .await;
    assert_eq!(illegal.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(illegal.1, json!({ "error": "invalid_task_request" }));
}

#[tokio::test]
async fn a04_unknown_route_returns_standard_404() {
    let (app, _temp) = app().await;
    let response = send(
        app,
        Request::get("/api/unknown").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(response.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a05_task_api_schema_is_versioned_and_machine_readable() {
    let (app, _temp) = app().await;
    let response = send(
        app,
        Request::get("/api/schema/tasks")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(response.0, StatusCode::OK);
    assert_eq!(response.1["api_version"], "1");
    assert_eq!(response.1["schema"]["title"], "Octog Task API");
    assert_eq!(
        response.1["schema"]["properties"]["task_id"]["pattern"],
        "^[A-Za-z0-9][A-Za-z0-9._-]{0,254}$"
    );
}

#[tokio::test]
async fn request_definitions_apply_the_same_field_constraints_as_the_root() {
    let (app, _temp) = app().await;
    let (_, body) = send(
        app,
        Request::get("/api/schema/tasks")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let schema = &body["schema"];
    for (name, fields) in [
        ("create_request", &["task_id", "created_at_millis"][..]),
        ("cancel_request", &["cancelled_at_millis"][..]),
    ] {
        let request = &schema["$defs"][name];
        assert_eq!(request["type"], "object");
        assert_eq!(request["required"], json!(fields));
        for field in fields {
            let reference = request["properties"][field]["$ref"].as_str().unwrap();
            assert_eq!(reference, format!("#/properties/{field}"));
            let property = schema
                .pointer(reference.strip_prefix('#').unwrap())
                .unwrap();
            if *field == "task_id" {
                assert_eq!(property["type"], "string");
                // Some JSON Schema regex engines match '$' before a final newline.
                assert_eq!(property["not"]["pattern"], r"__|\s");
            } else {
                assert_eq!(property["type"], "integer");
                assert_eq!(property["minimum"], 1);
                assert_eq!(property["maximum"], i64::MAX);
            }
        }
    }
}

#[tokio::test]
async fn task_requests_enforce_id_and_timestamp_boundaries() {
    let (app, _temp) = app().await;
    let overflow = i64::MAX as u64 + 1;
    for (id, time) in [("job_1".to_owned(), 1), ("x".repeat(255), i64::MAX)] {
        let create = json!({"task_id": id, "created_at_millis": time});
        let result = send(app.clone(), json_request("POST", "/api/tasks", create)).await;
        assert_eq!(result.0, StatusCode::CREATED);
        let cancel = json!({"cancelled_at_millis": time});
        let uri = format!("/api/tasks/{id}/cancel");
        let result = send(app.clone(), json_request("POST", &uri, cancel)).await;
        assert_eq!(result.0, StatusCode::OK);
        assert_eq!(result.1["updated_at_millis"], time);
    }
    for id in [
        "job__1".to_owned(),
        "x".repeat(256),
        "job\n".to_owned(),
        format!("{}\n", "x".repeat(255)),
    ] {
        let create = json!({"task_id": id, "created_at_millis": 1});
        let result = send(app.clone(), json_request("POST", "/api/tasks", create)).await;
        assert_eq!(
            result,
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"error": "invalid_task_request"})
            )
        );
    }
    for (uri, field, base) in [
        ("/api/tasks", "created_at_millis", json!({"task_id": "job"})),
        ("/api/tasks/job/cancel", "cancelled_at_millis", json!({})),
    ] {
        for (time, error) in [
            (None, "invalid_json"),
            (Some(json!("1")), "invalid_json"),
            (Some(json!(0)), "invalid_task_request"),
            (Some(json!(overflow)), "invalid_task_request"),
        ] {
            let mut body = base.clone();
            if let Some(time) = time {
                body[field] = time;
            }
            let result = send(app.clone(), json_request("POST", uri, body)).await;
            assert_eq!(
                result,
                (StatusCode::UNPROCESSABLE_ENTITY, json!({"error": error}))
            );
        }
    }
}

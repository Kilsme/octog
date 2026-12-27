// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! The standalone service must register the review route but never infer an identity.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use octog::bootstrap::{Config, build_persistent};
use tower::ServiceExt;

#[tokio::test]
async fn standalone_denies_forged_identity_before_parsing_or_lookup() {
    let dir = tempfile::tempdir().unwrap();
    let (mut composition, _publisher) = build_persistent(&Config::new(dir.path())).await.unwrap();
    let router = composition.service().unwrap().router();
    let response = router
        .oneshot(
            Request::post("/api/operations/missing/review?reviewer=admin")
                .header("x-reviewer", "admin")
                .header("authorization", "Bearer untrusted")
                .header("content-type", "application/json")
                .body(Body::from("{"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], br#"{"error":"unauthorized"}"#);
}

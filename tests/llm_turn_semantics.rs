// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Turn semantics the streaming loop must guarantee (RFC 0012 §5.1, §5.5).
//!
//! Six claims are pinned here, each one a way a turn can go wrong without the caller noticing:
//!
//! - a multi-byte character split across two reads arrives intact, not as U+FFFD;
//! - cancelling a turn ends it promptly even while the provider sends nothing;
//! - cancelling a turn does not cancel the Session;
//! - a second prompt is refused while a turn runs, rather than interleaved with it;
//! - a turn that failed leaves no trace in the transcript;
//! - `finish_reason=length` is a truncation, not a completed answer.
//!
//! They live in their own file because the other LLM tests assert on request bodies, while these
//! assert on what the caller observes.

mod common;

use std::time::Duration;

use serde_json::json;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use common::{FakeProvider, Reply};
use octog::adapters::engines::llm::ModelProviderEngine;
use octog::adapters::engines::llm::config::{LlmEngineConfig, ProviderKind};
use octog::contracts::errors::AgentError;
use octog::contracts::models::{EffortTier, Track};
use octog::contracts::ports::{ExecutionEnginePort, SessionOptions};

fn options() -> SessionOptions {
    SessionOptions {
        track: Track::Chat,
        workdir: ".".to_string(),
        effort: EffortTier::Medium,
        model: None,
        ..SessionOptions::default()
    }
}

/// Builds an engine pointed at `provider`.
fn engine_at(provider: &FakeProvider, timeout: Duration) -> ModelProviderEngine {
    let config = LlmEngineConfig::new("gpt-test", "http://placeholder")
        .provider(ProviderKind::OpenAi)
        .with_base_url(provider.base_url())
        .request_timeout(timeout);
    ModelProviderEngine::new("llm:test", config, None).expect("valid configuration")
}

/// Eight three-byte characters (U+4E2D U+6587 U+5185 U+5BB9 U+6CA1 U+6709 U+635F U+574F),
/// spelled as escapes because this repository keeps Han characters out of source files.
const CJK: &str = "\u{4e2d}\u{6587}\u{5185}\u{5bb9}\u{6ca1}\u{6709}\u{635f}\u{574f}";

fn text_frame(text: &str) -> String {
    json!({
        "choices": [{ "delta": { "content": text }, "finish_reason": "stop" }]
    })
    .to_string()
}

#[tokio::test]
async fn a_multibyte_character_split_across_reads_arrives_intact() {
    // End-to-end companion to the decoder unit test. The client's read boundaries are decided by
    // the transport, so this cannot guarantee that a character is split — the deterministic
    // regression for that lives in `stream.rs` next to the decoder. What this adds is the whole
    // path: bytes on a socket, the engine's turn loop, and the string the caller receives.
    let provider = FakeProvider::start(vec![Reply::SseSplit {
        frames: vec![text_frame(CJK)],
        // Few bytes per write so a character has a good chance of straddling a read.
        bytes: 2,
    }])
    .await;
    let engine = engine_at(&provider, Duration::from_secs(5));
    let session = engine.create_session(options()).await.expect("session");
    let (tx, _rx) = mpsc::channel(64);

    let answer = session
        .prompt("hello".to_string(), tx)
        .await
        .expect("the turn succeeds");

    assert_eq!(answer, CJK);
    assert!(
        !answer.contains('\u{FFFD}'),
        "a split character became a replacement character: {answer}"
    );
}

#[tokio::test]
async fn cancel_ends_a_turn_that_receives_no_data() {
    let provider = FakeProvider::start(vec![Reply::Hang]).await;
    let engine = engine_at(&provider, Duration::from_secs(5));
    let session = engine.create_session(options()).await.expect("session");
    let (tx, _rx) = mpsc::channel(8);

    let started = Instant::now();
    let prompt = session.prompt("hello".to_string(), tx);
    let cancel = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        session.cancel().await.expect("cancel is idempotent");
    };
    let (result, ()) = tokio::join!(prompt, cancel);
    let elapsed = started.elapsed();

    assert!(
        matches!(result, Err(AgentError::Cancelled)),
        "a cancelled turn must report Cancelled, got {result:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "the turn waited for the request timeout instead of the cancellation: {elapsed:?}"
    );
}

#[tokio::test]
async fn a_cancel_stops_only_the_turn_it_was_issued_for() {
    let provider =
        FakeProvider::start(vec![Reply::Hang, Reply::Sse(vec![text_frame("after")])]).await;
    let engine = engine_at(&provider, Duration::from_secs(5));
    let session = engine.create_session(options()).await.expect("session");

    let (tx, _rx) = mpsc::channel(8);
    let prompt = session.prompt("first".to_string(), tx);
    let cancel = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        session.cancel().await.expect("cancel is idempotent");
    };
    let (result, ()) = tokio::join!(prompt, cancel);
    assert!(
        matches!(result, Err(AgentError::Cancelled)),
        "the cancelled turn must report Cancelled, got {result:?}"
    );

    // The cancellation belongs to the turn that was running. If it lived on the Session, this
    // prompt would return `Cancelled` before ever reaching the provider.
    let (tx_after, _rx_after) = mpsc::channel(8);
    let answer = session
        .prompt("second".to_string(), tx_after)
        .await
        .expect("a cancelled turn must not cancel the session");
    assert_eq!(answer, "after");
}

#[tokio::test]
async fn cancelling_an_error_body_read_promptly_releases_the_turn() {
    let (flushed, received) = oneshot::channel();
    let provider = FakeProvider::start(vec![
        Reply::PartialStatus {
            status: 503,
            flushed,
        },
        Reply::Sse(vec![text_frame("after")]),
    ])
    .await;
    let engine = engine_at(&provider, Duration::from_secs(5));
    let session = engine.create_session(options()).await.expect("session");

    let (tx_first, _rx_first) = mpsc::channel(8);
    let mut prompt = session.prompt("first".to_string(), tx_first);
    tokio::select! {
        result = &mut prompt => panic!("turn ended before the partial response: {result:?}"),
        sent = received => sent.expect("provider flushed the partial response"),
    }
    // Keep polling while the client processes the headers and waits for the missing byte.
    assert!(
        tokio::time::timeout(Duration::from_millis(150), &mut prompt)
            .await
            .is_err(),
        "the incomplete response must still be pending"
    );

    let started = Instant::now();
    session.cancel().await.expect("cancel the stalled turn");
    let result = prompt.await;
    let elapsed = started.elapsed();
    assert!(
        matches!(result, Err(AgentError::Cancelled)),
        "a cancelled error-body read must report Cancelled, got {result:?}"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "the turn took {elapsed:?} to finish after cancellation"
    );

    let (tx_second, _rx_second) = mpsc::channel(8);
    let answer = session
        .prompt("second".to_string(), tx_second)
        .await
        .expect("the session must accept a new turn after cancellation");
    assert_eq!(answer, "after");
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1]["messages"],
        json!([{"role": "user", "content": "second"}]),
        "the cancelled turn must not enter the next request"
    );
}

#[tokio::test]
async fn timeout_while_reading_an_error_body_preserves_the_request_deadline() {
    let (flushed, mut received) = oneshot::channel();
    let provider = FakeProvider::start(vec![Reply::PartialStatus {
        status: 503,
        flushed,
    }])
    .await;
    let engine = engine_at(&provider, Duration::from_secs(1));
    let session = engine.create_session(options()).await.expect("session");
    let (tx, _rx) = mpsc::channel(8);
    let started = Instant::now();
    let result = session.prompt("first".to_string(), tx).await;
    received
        .try_recv()
        .expect("provider flushed the partial response before timeout");
    assert!(
        matches!(result, Err(AgentError::Timeout { millis: 1_000 })),
        "an incomplete error body must preserve the one-second timeout, got {result:?}"
    );
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "the error-body read must keep its request timeout"
    );
}

#[tokio::test]
async fn a_second_prompt_is_refused_while_a_turn_runs() {
    let provider = FakeProvider::start(vec![
        // The first turn accepts the connection and never answers, so it owns the slot until its
        // own request timeout fires.
        Reply::Hang,
        Reply::Sse(vec![text_frame("third")]),
    ])
    .await;
    let engine = engine_at(&provider, Duration::from_millis(300));
    let session = engine.create_session(options()).await.expect("session");

    let (tx_first, _rx_first) = mpsc::channel(8);
    let (tx_second, _rx_second) = mpsc::channel(8);
    let first = session.prompt("first".to_string(), tx_first);
    let second = session.prompt("second".to_string(), tx_second);
    let (first, second) = tokio::join!(first, second);

    assert!(
        matches!(first, Err(AgentError::Timeout { .. })),
        "the running turn must fail on its own terms, not be answered by the other one: {first:?}"
    );
    match second {
        Err(AgentError::SessionBusy { session_id }) => {
            assert_eq!(session_id, session.session_id());
        }
        other => panic!("a concurrent prompt must be refused with SessionBusy, got {other:?}"),
    }

    // The refusal left nothing behind: the slot is free and the transcript holds only this turn.
    let (tx_third, _rx_third) = mpsc::channel(8);
    let answer = session
        .prompt("third".to_string(), tx_third)
        .await
        .expect("the slot is released after the running turn ends");
    assert_eq!(answer, "third");

    let bodies = provider.requests();
    assert_eq!(
        bodies.len(),
        2,
        "the refused prompt must not reach the provider"
    );
    let messages = bodies[1]["messages"]
        .as_array()
        .expect("the request carries a message array");
    assert_eq!(
        messages.len(),
        1,
        "the failed turn must not be replayed as history: {messages:?}"
    );
    assert_eq!(messages[0]["content"], "third");
}

#[tokio::test]
async fn a_failed_turn_leaves_no_trace_in_the_transcript() {
    let provider = FakeProvider::start(vec![
        Reply::Status(500, "{}".to_string()),
        Reply::Sse(vec![text_frame("ok")]),
    ])
    .await;
    let engine = engine_at(&provider, Duration::from_secs(5));
    let session = engine.create_session(options()).await.expect("session");

    let (tx_fail, _rx_fail) = mpsc::channel(8);
    let failed = session.prompt("please fail".to_string(), tx_fail).await;
    assert!(failed.is_err(), "the first turn must fail");

    let (tx_ok, _rx_ok) = mpsc::channel(8);
    let answered = session
        .prompt("second".to_string(), tx_ok)
        .await
        .expect("the second turn succeeds");
    assert_eq!(answered, "ok");

    let bodies = provider.requests();
    assert_eq!(bodies.len(), 2, "both turns reached the provider");
    let messages = bodies[1]["messages"]
        .as_array()
        .expect("the request carries a message array");
    assert_eq!(
        messages.len(),
        1,
        "the failed turn must not be replayed as history: {messages:?}"
    );
    assert_eq!(messages[0]["content"], "second");
}

#[tokio::test]
async fn a_length_finish_reason_is_not_a_completed_answer() {
    let provider = FakeProvider::start(vec![Reply::Sse(vec![
        json!({
            "choices": [{ "delta": { "content": "partial" }, "finish_reason": "length" }]
        })
        .to_string(),
    ])])
    .await;
    let engine = engine_at(&provider, Duration::from_secs(5));
    let session = engine.create_session(options()).await.expect("session");
    let (tx, _rx) = mpsc::channel(8);

    let result = session.prompt("hello".to_string(), tx).await;

    match result {
        Err(AgentError::Protocol { reason }) => {
            assert!(
                reason.contains("finish_reason=length"),
                "the error must name the reason: {reason}"
            );
        }
        other => panic!("a truncated turn must not succeed: {other:?}"),
    }
}

#[tokio::test]
async fn a_content_filter_finish_reason_is_not_a_completed_answer() {
    let provider = FakeProvider::start(vec![Reply::Sse(vec![
        json!({
            "choices": [{ "delta": {}, "finish_reason": "content_filter" }]
        })
        .to_string(),
    ])])
    .await;
    let engine = engine_at(&provider, Duration::from_secs(5));
    let session = engine.create_session(options()).await.expect("session");
    let (tx, _rx) = mpsc::channel(8);

    let result = session.prompt("hello".to_string(), tx).await;

    match result {
        Err(AgentError::Protocol { reason }) => {
            assert!(
                reason.contains("content_filter"),
                "the error must name the reason: {reason}"
            );
        }
        other => panic!("a filtered turn must not succeed: {other:?}"),
    }
}

#[tokio::test]
async fn regression_eof_without_a_terminal_frame_fails_and_rolls_back() {
    use octog::contracts::events::AgentEvent;
    let partial = json!({"choices":[{"delta":{"content":"partial"},"finish_reason":null}]});
    let provider = FakeProvider::start(vec![
        Reply::RawSse(format!("data: {partial}\n\n")),
        Reply::Sse(vec![text_frame("ok")]),
    ])
    .await;
    let session = engine_at(&provider, Duration::from_secs(5))
        .create_session(options())
        .await
        .unwrap();
    let (tx, mut rx) = mpsc::channel(8);
    let result = session.prompt("first".into(), tx).await;
    assert!(
        matches!(result, Err(AgentError::Protocol { .. })),
        "{result:?}"
    );
    assert!(matches!(
        rx.recv().await,
        Some(AgentEvent::TextDelta { .. })
    ));
    assert!(matches!(rx.recv().await, Some(AgentEvent::Failed { .. })));
    assert!(rx.recv().await.is_none());

    let (tx, _rx) = mpsc::channel(8);
    assert_eq!(session.prompt("second".into(), tx).await.unwrap(), "ok");
    let bodies = provider.requests();
    assert_eq!(bodies[1]["messages"].as_array().unwrap().len(), 1);
    assert_eq!(bodies[1]["messages"][0]["content"], "second");
}

#[tokio::test]
async fn regression_eof_flushes_a_terminal_frame_without_a_newline() {
    let delta = json!({"choices":[{"delta":{"content":"ok"}}]});
    for body in [
        format!("data: {delta}\n\ndata: [DONE]"),
        format!("data: {}", text_frame("ok")),
    ] {
        let provider = FakeProvider::start(vec![Reply::RawSse(body)]).await;
        let session = engine_at(&provider, Duration::from_secs(5))
            .create_session(options())
            .await
            .unwrap();
        let (tx, _rx) = mpsc::channel(8);
        assert_eq!(session.prompt("hello".into(), tx).await.unwrap(), "ok");
    }
}

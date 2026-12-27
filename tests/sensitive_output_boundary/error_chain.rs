// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! The error-chain surface: an error that holds or concerns a credential renders it in no form
//! (`Display`, `Debug`, the source chain or a context wrapper).

use std::collections::BTreeSet;
use std::fmt;
use std::time::{Duration, Instant};

use octog::contracts::errors::{AgentError, EngineError, LockError, StorageError};
use octog::kernel::scoped_token::ScopedTokenValue as Token;
use octog::kernel::scoped_token::{
    MonotonicClock, ScopedToken, ScopedTokenError, ScopedTokenManager,
};

/// The secret part of a token: the value itself and its body without the fixed prefix.
fn token_secrets(token: &Token) -> [&str; 2] {
    let whole = token.as_str();
    let body = whole.strip_prefix("octog_scoped_").unwrap_or(whole);
    [whole, body]
}

/// Every form in which an error can be rendered by a logger or an error dump.
fn rendered_forms(error: &(dyn std::error::Error + 'static)) -> Vec<(&'static str, String)> {
    let mut forms = vec![
        ("Display", error.to_string()),
        ("Debug", format!("{error:?}")),
        ("alternate Debug", format!("{error:#?}")),
    ];
    let mut chain = Vec::new();
    let mut source = error.source();
    while let Some(error) = source {
        chain.push(format!("{error} / {error:?} / {error:#?}"));
        source = error.source();
    }
    forms.push(("source chain", chain.join(" | ")));
    forms
}

fn assert_token_absent(forms: &[(&'static str, String)], token: &Token, what: &str) {
    for (form, text) in forms {
        for secret in token_secrets(token) {
            assert!(
                !text.contains(secret),
                "{what}: the token appears in its {form} form"
            );
        }
    }
}

#[derive(Debug)]
struct FixedClock(Instant);

impl MonotonicClock for FixedClock {
    fn now(&self) -> Instant {
        self.0
    }
}

/// An error that holds a token. The product has no error type of its own that stores a
/// `ScopedTokenValue`; this wrapper puts the product's redacting type inside a standard
/// `Debug` error, which is the shape a future error type would have.
#[derive(Debug)]
struct TokenEnvelope {
    token: Token,
}

impl fmt::Display for TokenEnvelope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The message names the state only: the same rule the product's `Debug` follows.
        let state = if self.token.as_str().is_empty() {
            "empty"
        } else {
            "present"
        };
        write!(formatter, "a scoped token ({state}) was rejected")
    }
}

impl std::error::Error for TokenEnvelope {}

#[test]
fn a05_token_debug_shows_the_type_and_the_state_only() {
    let mut manager = ScopedTokenManager::new();
    let token = manager.issue_chat(Duration::from_secs(60));

    assert_eq!(format!("{token:?}"), "ScopedTokenValue { .. }");
    assert_eq!(format!("{token:#?}"), "ScopedTokenValue { .. }");
}

/// Redaction: every standard rendering that can reach a log or an error dump shows the
/// token's type, never its value.
#[test]
fn token_value_is_redacted_in_every_debug_rendering() {
    let mut manager = ScopedTokenManager::new();
    let first = manager.issue_chat(Duration::from_secs(60));
    let second = manager.issue_task(
        octog::contracts::models::TaskId::new("task-1"),
        BTreeSet::from(["workspace:read".to_string()]),
        Duration::from_secs(60),
    );
    manager.revoke(&second);

    let manager_debug = format!("{manager:?}");
    let manager_debug_alternate = format!("{manager:#?}");
    let pair = vec![first.clone(), second.clone()];
    let optional: Option<&Token> = Some(&first);
    let result: Result<&Token, ScopedTokenError> = Ok(&first);
    let boxed: Box<dyn fmt::Debug> = Box::new(first.clone());
    let erased: Box<dyn std::error::Error> = Box::new(TokenEnvelope {
        token: second.clone(),
    });
    let renderings = [
        format!("{pair:?}"),
        format!("{optional:?}"),
        format!("{result:?}"),
        format!("{boxed:?}"),
        format!("{erased:?}"),
        manager_debug,
        manager_debug_alternate,
    ];

    // The value exists and is readable through the one accessor meant for callers, so the
    // absence below is a property of the renderings, not of a missing value.
    assert!(first.as_str().starts_with("octog_scoped_"));
    for rendering in &renderings {
        for token in [&first, &second] {
            assert!(
                !rendering.contains(token.as_str()),
                "a Debug rendering exposes the token: {rendering}"
            );
        }
    }
}

/// Redaction of a binding: the immutable record a validation returns describes the token's
/// scope and owner, and carries no value.
#[test]
fn token_binding_debug_carries_no_token_value() {
    let mut manager = ScopedTokenManager::new();
    let task_id = octog::contracts::models::TaskId::new("task-1");
    let token = manager.issue_task(
        task_id.clone(),
        BTreeSet::from(["workspace:read".to_string()]),
        Duration::from_secs(60),
    );
    let binding: &ScopedToken = manager
        .validate(
            &token,
            Some(&task_id),
            octog::contracts::models::Track::Task,
            &BTreeSet::from(["workspace:read".to_string()]),
        )
        .expect("a fresh token validates");

    let rendered = format!("{binding:?} {binding:#?}");
    assert!(rendered.contains("workspace:read"), "{rendered}");
    assert_token_absent(&[("binding Debug", rendered)], &token, "the binding");
}

/// Fail-closed: every reason a token can be rejected for is produced by the real validator and
/// rendered in every form; none of them echoes the token that was presented.
#[test]
fn a04_rejection_errors_never_echo_the_presented_token() {
    let start = Instant::now();
    let mut manager = ScopedTokenManager::new();
    manager.replace_clock(Box::new(FixedClock(start)));
    let task_id = octog::contracts::models::TaskId::new("task-1");
    let other_task = octog::contracts::models::TaskId::new("task-2");
    let scopes = BTreeSet::from(["workspace:read".to_string()]);
    let token = manager.issue_task(task_id.clone(), scopes.clone(), Duration::from_secs(60));
    let presented = [
        (
            "wrong task",
            (
                Some(&other_task),
                octog::contracts::models::Track::Task,
                scopes.clone(),
            ),
        ),
        (
            "wrong track",
            (None, octog::contracts::models::Track::Chat, BTreeSet::new()),
        ),
        (
            "missing scope",
            (
                Some(&task_id),
                octog::contracts::models::Track::Task,
                BTreeSet::from(["workspace:write".to_string()]),
            ),
        ),
        (
            "fresh token",
            (
                Some(&task_id),
                octog::contracts::models::Track::Task,
                scopes.clone(),
            ),
        ),
    ];

    let mut rejections: Vec<(&'static str, ScopedTokenError)> = Vec::new();
    for (label, (task, track, required)) in &presented {
        match manager.validate(&token, *task, *track, required) {
            Ok(_) => assert_eq!(*label, "fresh token", "`{label}` must be rejected"),
            Err(error) => {
                assert_ne!(*label, "fresh token", "a fresh token must validate");
                rejections.push((label, error));
            }
        }
    }

    manager.revoke(&token);
    rejections.push((
        "revoked",
        manager
            .validate(
                &token,
                Some(&task_id),
                octog::contracts::models::Track::Task,
                &scopes,
            )
            .expect_err("a revoked token is rejected"),
    ));

    // A token that was never issued: well-formed, so it reaches the lookup.
    let stranger_body = "0123456789abcdef".repeat(4);
    let stranger =
        Token::parse(&format!("octog_scoped_{stranger_body}")).expect("a well-formed token");
    rejections.push((
        "never issued",
        manager
            .validate(
                &stranger,
                Some(&task_id),
                octog::contracts::models::Track::Task,
                &scopes,
            )
            .expect_err("an unknown token is rejected"),
    ));

    // A second token expires.
    let expiring = manager.issue_task(task_id.clone(), scopes.clone(), Duration::from_secs(60));
    manager.replace_clock(Box::new(FixedClock(start + Duration::from_secs(60))));
    rejections.push((
        "expired",
        manager
            .validate(
                &expiring,
                Some(&task_id),
                octog::contracts::models::Track::Task,
                &scopes,
            )
            .expect_err("an expired token is rejected"),
    ));

    let mut kinds = Vec::new();
    for (label, error) in &rejections {
        kinds.push(*label);
        let forms = rendered_forms(error);
        assert!(
            !forms[0].1.is_empty(),
            "`{label}` must explain the rejection in its Display form"
        );
        assert_token_absent(&forms, &token, &format!("the `{label}` rejection"));
        assert_token_absent(&forms, &stranger, &format!("the `{label}` rejection"));
        assert_token_absent(&forms, &expiring, &format!("the `{label}` rejection"));
    }
    assert_eq!(
        kinds.join(","),
        "wrong task,wrong track,missing scope,revoked,never issued,expired"
    );
}

/// Context wrappers: a `Display` message, a `Debug` dump and the `anyhow` chain around a
/// rejected token.
#[test]
fn a04_context_wrappers_never_echo_the_token() {
    let mut manager = ScopedTokenManager::new();
    let token = manager.issue_chat(Duration::from_secs(60));
    let rejection = manager
        .validate(
            &token,
            None,
            octog::contracts::models::Track::Task,
            &BTreeSet::new(),
        )
        .expect_err("a Chat token is rejected on the Task track");

    let wrapped = anyhow::Error::new(rejection).context("the permission handler rejected the call");
    let chain: Vec<String> = wrapped
        .chain()
        .flat_map(|error| vec![error.to_string(), format!("{error:?}")])
        .collect();
    let forms = [
        format!("{wrapped}"),
        format!("{wrapped:?}"),
        format!("{wrapped:#?}"),
        chain.join(" | "),
    ];
    for form in &forms {
        assert!(
            form.contains("the permission handler rejected the call"),
            "the context must stay readable: {form}"
        );
        for secret in token_secrets(&token) {
            assert!(!form.contains(secret), "a context wrapper echoes the token");
        }
    }
}

/// An error that stores the token itself: its own `Display`, its derived `Debug`, the standard
/// error dump and a context chain above it all stay free of the value.
#[test]
fn a04_an_error_holding_a_token_renders_it_in_no_form() {
    let mut manager = ScopedTokenManager::new();
    let token = manager.issue_chat(Duration::from_secs(60));
    let error = TokenEnvelope {
        token: token.clone(),
    };

    let forms = rendered_forms(&error);
    assert_eq!(forms[0].1, "a scoped token (present) was rejected");
    assert!(forms[1].1.starts_with("TokenEnvelope"), "{:?}", forms[1]);
    assert_token_absent(&forms, &token, "the error holding the token");

    let wrapped = anyhow::Error::new(TokenEnvelope {
        token: token.clone(),
    })
    .context("the MCP server rejected the authorization");
    let chain: Vec<String> = wrapped
        .chain()
        .map(|error| format!("{error} {error:?} {error:#?}"))
        .collect();
    let forms = [
        format!("{wrapped}"),
        format!("{wrapped:?}"),
        format!("{wrapped:#?}"),
        chain.join(" | "),
    ];
    assert!(
        forms[0].contains("the MCP server rejected the authorization"),
        "the context must stay readable: {}",
        forms[0]
    );
    assert_token_absent(
        &[
            ("anyhow Display", forms[0].clone()),
            ("anyhow Debug", forms[1].clone()),
            ("anyhow alternate Debug", forms[2].clone()),
            ("anyhow chain", forms[3].clone()),
        ],
        &token,
        "the wrapped error",
    );
}

/// A-02 and A-03: errors built from empty, zero and boundary values render without a panic and
/// keep a stable message.
#[test]
fn a02_a03_errors_from_boundary_values_render_without_a_panic() {
    let cases: Vec<(&str, Box<dyn std::error::Error + Send + Sync>)> = vec![
        (
            "timeout of zero",
            Box::new(AgentError::Timeout { millis: 0 }),
        ),
        (
            "empty engine id",
            Box::new(EngineError::NotFound {
                engine: String::new(),
            }),
        ),
        (
            "empty failure reason",
            Box::new(AgentError::Engine(EngineError::StartupFailed {
                engine: String::new(),
                reason: String::new(),
            })),
        ),
        (
            "lock timeout with zero resources",
            Box::new(LockError::Timeout {
                count: 0,
                millis: 0,
            }),
        ),
        (
            "corrupt storage without a reason",
            Box::new(StorageError::Corrupt {
                reason: String::new(),
            }),
        ),
        (
            "very long reason",
            Box::new(StorageError::Unavailable {
                reason: "x".repeat(64 * 1024),
            }),
        ),
    ];

    // A boundary value is rendered, not dropped: every form has content.
    for (label, error) in &cases {
        let display = error.to_string();
        assert!(!display.is_empty(), "`{label}` has a Display form");
        let forms = rendered_forms(error.as_ref());
        for form in ["Debug", "alternate Debug"] {
            let rendered = forms
                .iter()
                .find(|(name, _)| *name == form)
                .map(|(_, rendered)| rendered.as_str())
                .unwrap_or_else(|| panic!("`{label}` has no {form} form"));
            assert!(!rendered.is_empty(), "`{label}` has a {form} form");
        }
    }
    // The value of a boundary case stays readable in `Display`: an empty value, zero and
    // false do not collapse into each other.
    let messages: Vec<String> = cases.iter().map(|(_, error)| error.to_string()).collect();
    let distinct: BTreeSet<&String> = messages.iter().collect();
    assert_eq!(
        distinct.len(),
        messages.len(),
        "the boundary cases keep different messages: {messages:?}"
    );

    // The 64 KiB reason is carried in full: the exact length, and nothing but the reason.
    let long_reason = "x".repeat(64 * 1024);
    let error = StorageError::Unavailable {
        reason: long_reason.clone(),
    };
    let display = error.to_string();
    assert_eq!(
        display,
        format!("storage unavailable: {long_reason}"),
        "a 64 KiB reason is rendered in full"
    );
    assert_eq!(display.len(), "storage unavailable: ".len() + 64 * 1024);
    assert!(
        display
            .bytes()
            .skip("storage unavailable: ".len())
            .all(|byte| byte == b'x'),
        "the rendered reason holds the reason and nothing else"
    );
    assert_eq!(
        AgentError::Timeout { millis: 0 }.to_string(),
        "timed out after 0 ms"
    );
}

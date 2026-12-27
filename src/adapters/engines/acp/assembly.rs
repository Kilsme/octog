// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Assembling the ACP `session/new` request from [`SessionOptions`] (RFC 0006 §2.6 item 4, P23-B B-12).
//!
//! Pure: no I/O and no process. The handshake's `InitializeResponse` decides what may be sent,
//! because the protocol forbids sending `systemPrompt` to an agent that did not advertise it and
//! forbids a mode the agent did not advertise. MCP servers are passed in the SDK's stdio form
//! with `env` as the array of `{name, value}` the schema defines (never the object form).

use std::path::PathBuf;

use agent_client_protocol::v1::schema::{
    ContentBlock, EnvVariable, McpServer, McpServerStdio, NewSessionRequest, SessionCapabilities,
    SetSessionModeRequest, SystemPrompt, SystemPromptMode, TextContent,
};

use crate::contracts::ports::{SessionOptions, SystemPromptMode as SpecMode};

/// Derive the wire id from the preset and the immutable session options together.
pub(super) fn set_mode(
    engine: &str,
    session_id: &str,
    options: &SessionOptions,
) -> Option<SetSessionModeRequest> {
    options.validate().ok()?;
    let preset = super::preset::PRESETS
        .iter()
        .find(|preset| preset.engine_id == engine)?;
    let id = preset.mode_id(options.permission_mode)?;
    Some(SetSessionModeRequest::new(session_id.to_owned(), id))
}

/// Builds the `session/new` request for `options` against the agent's advertised session
/// capabilities.
pub fn new_session_request(
    options: &SessionOptions,
    capabilities: &SessionCapabilities,
) -> NewSessionRequest {
    session_request(options, capabilities, true)
}

/// Generic ACP transports do not receive built-in bridge extensions.
pub(super) fn session_request(
    options: &SessionOptions,
    capabilities: &SessionCapabilities,
    isolated: bool,
) -> NewSessionRequest {
    let mut request = NewSessionRequest::new(PathBuf::from(&options.workdir))
        .mcp_servers(options.mcp_servers.iter().map(mcp_server).collect());
    if isolated && let Some(meta) = super::config::session_metadata(options.permission_mode) {
        request = request.meta(meta);
    }
    if let Some(spec) = &options.system_prompt
        && let Some(prompt) = system_prompt(spec, capabilities)
    {
        request = request.system_prompt(prompt);
    }
    request
}

/// One direct mount in SDK form: stdio only, `env` as the array of `{name, value}`.
///
/// `DirectMcpServer` carries no environment today, so the array is empty; the shape is still
/// the array form so a future `env` field cannot accidentally become the rejected object form.
pub fn mcp_server(server: &crate::contracts::ports::DirectMcpServer) -> McpServer {
    McpServer::Stdio(
        McpServerStdio::new(server.name.clone(), PathBuf::from(&server.command))
            .args(server.args.clone())
            .env(Vec::<EnvVariable>::new()),
    )
}

/// The system prompt if, and only if, the agent lets octog send it.
///
/// - no `sessionCapabilities.systemPrompt` -> `None` (the protocol forbids sending it);
/// - `override` requested but not advertised -> sent as `append`, the mode every advertising
///   agent supports, rather than an error the agent would reject the session for.
pub fn system_prompt(
    spec: &crate::contracts::ports::SystemPromptSpec,
    capabilities: &SessionCapabilities,
) -> Option<SystemPrompt> {
    let advertised = capabilities.system_prompt.as_ref()?;
    let mode = match spec.mode {
        SpecMode::Append => SystemPromptMode::Append,
        SpecMode::Override => match advertised.mode.as_ref() {
            Some(mode) if mode.override_.is_some() => SystemPromptMode::Override,
            _ => SystemPromptMode::Append,
        },
    };
    Some(
        SystemPrompt::new(vec![ContentBlock::Text(TextContent::new(
            spec.text.clone(),
        ))])
        .mode(mode),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::ports::{DirectMcpAccess, DirectMcpServer, PermissionMode, SessionRole};
    use crate::contracts::skills::SkillRef;

    #[test]
    fn generic_transports_do_not_receive_preset_metadata() {
        let request = session_request(&options(), &capabilities(None), false);
        assert!(
            serde_json::to_value(request)
                .unwrap()
                .get("_meta")
                .is_none()
        );
    }

    #[test]
    fn run_requests_only_encode_admitted_modes_and_isolate_settings() {
        use super::super::preset::{CLAUDE_CODE, CODEX};
        let mut options = options();
        for (mode, expected) in [
            (PermissionMode::Default, "default"),
            (PermissionMode::ReadOnly, "read-only"),
            (PermissionMode::WorkspaceWrite, "workspace-write"),
        ] {
            options.role = SessionRole::Worker;
            options.permission_mode = mode;
            options.validate().unwrap();
            let first = set_mode(CLAUDE_CODE.engine_id, "sid", &options);
            let second = set_mode(CODEX.engine_id, "sid", &options);
            assert_eq!(first.is_some(), mode == PermissionMode::Default);
            assert_eq!(second.is_some(), mode != PermissionMode::Default);
            assert!(set_mode("acp:other", "sid", &options).is_none());
            assert_eq!(
                serde_json::to_value(first.or(second).unwrap()).unwrap(),
                serde_json::json!({"sessionId":"sid","modeId":expected})
            );
            let new =
                serde_json::to_value(new_session_request(&options, &capabilities(None))).unwrap();
            if mode == PermissionMode::Default {
                assert_eq!(
                    new["_meta"]["claudeCode"]["options"],
                    serde_json::json!({
                        "settingSources": [], "settings":{"disableAllHooks":true},
                        "allowDangerouslySkipPermissions":false
                    })
                );
            } else {
                assert!(new.get("_meta").is_none());
            }
        }
        options.role = SessionRole::Brain;
        options.permission_mode = PermissionMode::WorkspaceWrite;
        assert!(matches!(
            options.validate(),
            Err(crate::contracts::errors::AgentError::Engine(
                crate::contracts::errors::EngineError::Admission(
                    crate::contracts::harness::ReadinessReason::ModeUnsupported
                )
            ))
        ));
        assert!(set_mode(CODEX.engine_id, "sid", &options).is_none());
    }

    fn options() -> SessionOptions {
        SessionOptions {
            workdir: "/work".to_string(),
            mcp_servers: vec![DirectMcpServer {
                name: "fs".to_string(),
                command: "/bin/fs-mcp".to_string(),
                args: vec!["--ro".to_string()],
                access: DirectMcpAccess::ReadOnlyLocal,
            }],
            system_prompt: Some(crate::contracts::ports::SystemPromptSpec {
                mode: SpecMode::Override,
                text: "You are the brain.".to_string(),
            }),
            skills: vec![SkillRef {
                slug: "fanout".to_string(),
            }],
            ..SessionOptions::default()
        }
    }

    fn capabilities(override_mode: Option<bool>) -> SessionCapabilities {
        let mut caps = SessionCapabilities::default();
        caps.system_prompt = override_mode.map(|_| {
            let mut mode =
                agent_client_protocol::v1::schema::SessionSystemPromptModeCapabilities::default();
            mode.override_ = Some(Default::default());
            let mut prompt =
                agent_client_protocol::v1::schema::SessionSystemPromptCapabilities::default();
            prompt.mode = Some(mode);
            prompt
        });
        caps
    }

    /// B-12: the request carries `systemPrompt` (mode honoured) and `mcpServers[].env` in the
    /// array form, recorded via the serialized request (the test double for the wire).
    #[test]
    fn b12_request_carries_system_prompt_and_array_env() {
        let request = new_session_request(&options(), &capabilities(Some(true)));
        let json = serde_json::to_value(&request).expect("serialize");
        assert_eq!(json["cwd"], "/work");
        assert_eq!(json["systemPrompt"]["mode"], "override");
        assert_eq!(
            json["systemPrompt"]["content"][0]["text"],
            "You are the brain."
        );
        let servers = json["mcpServers"].as_array().expect("array");
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0]["name"], "fs");
        assert_eq!(servers[0]["command"], "/bin/fs-mcp");
        assert_eq!(servers[0]["args"], serde_json::json!(["--ro"]));
        assert_eq!(
            servers[0]["env"],
            serde_json::json!([]),
            "env must be an array"
        );
        assert!(
            servers[0]["env"].is_array(),
            "object form must never be produced"
        );
    }

    /// No advertised `systemPrompt` -> the field is omitted entirely (protocol requirement).
    #[test]
    fn b12_system_prompt_is_omitted_without_the_capability() {
        let request = new_session_request(&options(), &capabilities(None));
        let json = serde_json::to_value(&request).expect("serialize");
        assert!(json.get("systemPrompt").is_none());
    }

    /// `override` requested but only `append` advertised -> downgraded to `append`, not sent as
    /// an unsupported mode.
    #[test]
    fn b12_override_falls_back_to_append_when_not_advertised() {
        let mut caps = SessionCapabilities::default();
        caps.system_prompt = Some(Default::default());
        let request = new_session_request(&options(), &caps);
        let json = serde_json::to_value(&request).expect("serialize");
        assert_eq!(json["systemPrompt"]["mode"], "append");
    }

    /// No system prompt requested -> nothing is sent even when the agent advertises it.
    #[test]
    fn b12_no_prompt_requested_sends_none() {
        let mut opts = options();
        opts.system_prompt = None;
        let request = new_session_request(&opts, &capabilities(Some(true)));
        let json = serde_json::to_value(&request).expect("serialize");
        assert!(json.get("systemPrompt").is_none());
    }
}

// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Streaming response decoding for the model-provider engine (RFC 0012 §5.1).
//!
//! Two layers live here. [`SseDecoder`] handles the byte-level framing: chunks arrive on arbitrary
//! boundaries, so a JSON payload can be split across two reads and a line must not be parsed until
//! its newline shows up. [`Delta`] and [`ToolCallBuffer`] handle the meaning: text can be emitted
//! as it arrives, but a tool call is only usable once its argument fragments are complete, so they
//! are accumulated per `index` instead of being reported piecemeal.

use std::collections::BTreeMap;

use serde_json::Value;

/// A complete line from the event stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SseLine {
    /// A `data:` payload, still JSON text.
    Data(String),
    /// The `[DONE]` sentinel that ends a stream.
    Done,
}

/// Incremental decoder for the `text/event-stream` framing.
///
/// Only `data:` lines matter for this protocol; `event:`, `id:`, retry hints and `:` comments are
/// skipped rather than rejected, because providers add them freely and none of them change the
/// payload.
///
/// The buffer holds **bytes**, not text. A chunk boundary can fall inside a multi-byte character,
/// and decoding each chunk on its own replaces both halves with U+FFFD — a JSON parser cannot
/// repair that, so the damage would reach the caller as corrupted text. A line is decoded only
/// after its terminating newline arrives, which reassembles the character first.
#[derive(Debug, Default)]
pub(super) struct SseDecoder {
    buffer: Vec<u8>,
}

impl SseDecoder {
    /// Consumes one chunk and returns the lines it completed.
    ///
    /// Invalid UTF-8 in a completed line is a protocol error rather than something to repair: the
    /// payload is JSON, and text that was never received correctly has no correct reading.
    pub(super) fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseLine>, String> {
        self.buffer.extend_from_slice(chunk);
        let mut lines = Vec::new();
        while let Some(position) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let raw: Vec<u8> = self.buffer.drain(..=position).collect();
            // The drained byte slice includes the newline that ended the line; `classify` strips a
            // preceding CR.
            let line = std::str::from_utf8(&raw[..raw.len() - 1])
                .map_err(|error| format!("stream is not valid UTF-8: {error}"))?;
            if let Some(line) = classify(line) {
                lines.push(line);
            }
        }
        Ok(lines)
    }

    /// Flushes a trailing line that arrived without its newline.
    ///
    /// A provider that omits the final newline would otherwise lose the last chunk, which is
    /// exactly the chunk carrying `finish_reason` or the last argument fragment.
    pub(super) fn finish(&mut self) -> Result<Vec<SseLine>, String> {
        let raw = std::mem::take(&mut self.buffer);
        if raw.is_empty() {
            return Ok(Vec::new());
        }
        let line = std::str::from_utf8(&raw)
            .map_err(|error| format!("stream is not valid UTF-8: {error}"))?;
        Ok(classify(line).into_iter().collect())
    }
}

fn classify(line: &str) -> Option<SseLine> {
    let payload = line.trim_end_matches(['\n', '\r']).strip_prefix("data:")?;
    let payload = payload.trim();
    if payload == "[DONE]" {
        return Some(SseLine::Done);
    }
    if payload.is_empty() {
        return None;
    }
    Some(SseLine::Data(payload.to_string()))
}

/// One fragment of a streamed chunk.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Delta {
    /// Text content to append.
    pub text: Option<String>,
    /// Reasoning summary to append, when a reasoning field is configured.
    pub reasoning: Option<String>,
    /// Tool-call fragments in this chunk.
    pub tool_calls: Vec<ToolCallDelta>,
    /// `finish_reason` exactly as the provider spelled it, when this chunk carried one.
    ///
    /// Kept as text rather than a boolean: `length` and `content_filter` end the stream like `stop`
    /// does, but the turn is truncated, and treating them as a normal completion silently hands
    /// back a partial answer.
    pub finish_reason: Option<String>,
}

/// One fragment of a tool call.
///
/// The id and the name arrive on the first fragment only; arguments arrive spread over many.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ToolCallDelta {
    /// Position of the call within the assistant message.
    pub index: u32,
    /// Provider-assigned call id, present on the first fragment.
    pub id: Option<String>,
    /// Tool name, present on the first fragment.
    pub name: Option<String>,
    /// Argument fragment.
    pub arguments: Option<String>,
}

impl Delta {
    /// Whether this chunk carried nothing worth reporting.
    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.text.is_none()
            && self.reasoning.is_none()
            && self.tool_calls.is_empty()
            && self.finish_reason.is_none()
    }
}

/// Parses one `data:` payload.
///
/// `reasoning_field` is the configured field name for reasoning text; when it is `None` nothing is
/// read, so an endpoint that happens to use that key for ordinary text cannot inject thought
/// events.
pub(super) fn parse_delta(payload: &str, reasoning_field: Option<&str>) -> Result<Delta, String> {
    let value: Value = serde_json::from_str(payload)
        .map_err(|error| format!("malformed stream chunk: {error}"))?;

    if let Some(message) = value
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
    {
        return Err(format!(
            "the provider reported an error in the stream: {message}"
        ));
    }

    // A usage-only chunk has an empty `choices` array; that is legal, not an error.
    let Some(choice) = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
    else {
        return Ok(Delta::default());
    };

    let delta = choice.get("delta");
    let text = delta
        .and_then(|delta| delta.get("content"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    let reasoning = reasoning_field
        .and_then(|field| delta.and_then(|delta| delta.get(field)))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string);

    let tool_calls = delta
        .and_then(|delta| delta.get("tool_calls"))
        .and_then(Value::as_array)
        .map(|calls| calls.iter().filter_map(parse_tool_call_delta).collect())
        .unwrap_or_default();

    let finish_reason = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .filter(|reason| !reason.is_empty())
        .map(str::to_string);

    Ok(Delta {
        text,
        reasoning,
        tool_calls,
        finish_reason,
    })
}

fn parse_tool_call_delta(value: &Value) -> Option<ToolCallDelta> {
    let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let function = value.get("function");
    let name = function
        .and_then(|function| function.get("name"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_string);
    let arguments = function
        .and_then(|function| function.get("arguments"))
        .and_then(Value::as_str)
        .map(str::to_string);

    Some(ToolCallDelta {
        index,
        id,
        name,
        arguments,
    })
}

/// A tool call whose fragments have all arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CompleteToolCall {
    /// Provider-assigned call id.
    pub id: String,
    /// Tool name exactly as the provider spelled it (normalization happens at the engine boundary).
    pub name: String,
    /// Arguments as JSON text, exactly as assembled from the fragments.
    pub arguments: String,
}

/// One call being assembled.
#[derive(Debug, Default)]
struct PendingCall {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
}

/// Accumulates tool-call fragments across chunks, keyed by `index`.
#[derive(Debug, Default)]
pub(super) struct ToolCallBuffer {
    calls: BTreeMap<u32, PendingCall>,
}

impl ToolCallBuffer {
    /// Adds the fragments from one chunk.
    pub(super) fn absorb(&mut self, deltas: &[ToolCallDelta]) {
        for delta in deltas {
            let pending = self.calls.entry(delta.index).or_default();
            if let Some(id) = &delta.id {
                pending.id = Some(id.clone());
            }
            if let Some(name) = &delta.name {
                pending.name = Some(name.clone());
            }
            if let Some(arguments) = &delta.arguments {
                pending.arguments.push_str(arguments);
            }
        }
    }

    /// Finishes assembly, in the provider's own order.
    ///
    /// A call without an id or a name cannot be executed or echoed back, so it is a protocol
    /// violation rather than something to guess at.
    pub(super) fn finish(self) -> Result<Vec<CompleteToolCall>, String> {
        self.calls
            .into_iter()
            .map(|(index, pending)| {
                let id = pending
                    .id
                    .ok_or_else(|| format!("tool call {index} has no id"))?;
                let name = pending
                    .name
                    .ok_or_else(|| format!("tool call {index} has no name"))?;
                Ok(CompleteToolCall {
                    id,
                    name,
                    arguments: pending.arguments,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_split_across_chunks_is_not_parsed_early() {
        let mut decoder = SseDecoder::default();
        let first = decoder
            .push(br#"data: {"choices":[{"delta":{"con"#)
            .expect("valid UTF-8");
        assert!(first.is_empty(), "an incomplete line must not be emitted");
        let second = decoder.push(b"tent\":\"hi\"}}]}\n\n").expect("valid UTF-8");
        assert_eq!(
            second,
            vec![SseLine::Data(
                r#"{"choices":[{"delta":{"content":"hi"}}]}"#.to_string()
            )]
        );
    }

    /// Four three-byte characters, spelled as escapes because this repository keeps Han
    /// characters out of source files: U+4E2D U+6587 U+5185 U+5BB9.
    const CJK: &str = "\u{4e2d}\u{6587}\u{5185}\u{5bb9}";

    #[test]
    fn a_multibyte_character_split_across_chunks_is_reassembled() {
        // Every character is three bytes, so a split inside one is exactly the case that a
        // per-chunk lossy decode turns into U+FFFD.
        let payload =
            format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{CJK}\"}}}}]}}\n\n");
        let frame = payload.as_bytes();
        let split = frame
            .windows(2)
            .position(|pair| pair == [0xE4, 0xB8])
            .expect("the frame contains the character")
            + 1;

        let mut decoder = SseDecoder::default();
        let mut lines = decoder.push(&frame[..split]).expect("valid prefix");
        lines.extend(decoder.push(&frame[split..]).expect("valid suffix"));

        assert_eq!(lines.len(), 1);
        let SseLine::Data(payload) = &lines[0] else {
            panic!("expected a data line, got {:?}", lines[0]);
        };
        assert!(
            !payload.contains('\u{FFFD}'),
            "a split character must not become a replacement character: {payload}"
        );
        let delta = parse_delta(payload, None).expect("parses");
        assert_eq!(delta.text.as_deref(), Some(CJK));
    }

    #[test]
    fn invalid_utf8_is_a_protocol_error() {
        let mut decoder = SseDecoder::default();
        // 0xFF is never a valid UTF-8 lead byte, so this is corruption rather than a split.
        let error = decoder
            .push(b"data: {\"choices\":[]}\xff\n")
            .expect_err("corrupted bytes cannot be decoded");
        assert!(
            error.contains("not valid UTF-8"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn done_sentinel_and_other_fields_are_classified() {
        let mut decoder = SseDecoder::default();
        let lines = decoder
            .push(b": keep-alive\nevent: message\ndata: [DONE]\n")
            .expect("valid UTF-8");
        assert_eq!(lines, vec![SseLine::Done]);
    }

    #[test]
    fn a_trailing_line_without_newline_is_flushed() {
        let mut decoder = SseDecoder::default();
        assert!(
            decoder
                .push(b"data: {\"choices\":[]}")
                .expect("valid UTF-8")
                .is_empty()
        );
        assert_eq!(
            decoder.finish().expect("valid UTF-8"),
            vec![SseLine::Data("{\"choices\":[]}".to_string())]
        );
    }

    #[test]
    fn finish_reason_is_kept_verbatim() {
        let delta = parse_delta(
            r#"{"choices":[{"delta":{},"finish_reason":"length"}]}"#,
            None,
        )
        .expect("parses");
        assert_eq!(delta.finish_reason.as_deref(), Some("length"));
        assert!(!delta.is_empty(), "a finish_reason is information");
    }

    #[test]
    fn a_null_finish_reason_is_not_a_completion() {
        let delta = parse_delta(
            r#"{"choices":[{"delta":{"content":"x"},"finish_reason":null}]}"#,
            None,
        )
        .expect("parses");
        assert_eq!(delta.finish_reason, None);
    }

    #[test]
    fn usage_only_chunk_is_not_an_error() {
        let delta = parse_delta(r#"{"choices":[],"usage":{"total_tokens":12}}"#, None)
            .expect("a usage chunk is legal");
        assert!(delta.is_empty());
    }

    #[test]
    fn text_and_reasoning_are_separated_by_the_configured_field() {
        let payload =
            r#"{"choices":[{"delta":{"content":"answer","reasoning_content":"thinking"}}]}"#;

        let without = parse_delta(payload, None).expect("parses");
        assert_eq!(without.text.as_deref(), Some("answer"));
        assert_eq!(without.reasoning, None, "no field configured, no reasoning");

        let with = parse_delta(payload, Some("reasoning_content")).expect("parses");
        assert_eq!(with.reasoning.as_deref(), Some("thinking"));
    }

    #[test]
    fn tool_call_fragments_are_assembled_by_index() {
        let mut buffer = ToolCallBuffer::default();
        for payload in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"Bash","arguments":"{\"cmd\":"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"ls\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"call_b","function":{"name":"Read","arguments":"{}"}}]}}]}"#,
        ] {
            let delta = parse_delta(payload, None).expect("parses");
            buffer.absorb(&delta.tool_calls);
        }

        let calls = buffer.finish().expect("both calls are complete");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "call_a");
        assert_eq!(calls[0].name, "Bash");
        assert_eq!(calls[0].arguments, r#"{"cmd":"ls"}"#);
        assert_eq!(calls[1].id, "call_b");
        assert_eq!(calls[1].arguments, "{}");
    }

    #[test]
    fn a_call_without_a_name_is_a_protocol_violation() {
        let mut buffer = ToolCallBuffer::default();
        buffer.absorb(&[ToolCallDelta {
            index: 0,
            id: Some("call_a".to_string()),
            name: None,
            arguments: Some("{}".to_string()),
        }]);

        let error = buffer
            .finish()
            .expect_err("a nameless call cannot be executed");
        assert!(error.contains("no name"), "unexpected error: {error}");
    }
}

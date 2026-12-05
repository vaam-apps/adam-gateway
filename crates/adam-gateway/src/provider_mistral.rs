//! Mistral AI's adapter (ADR-AG-0005): `upstreamWire: mistral`, `POST {baseUrl}/chat/completions` with `baseUrl`
//! `https://api.mistral.ai/v1`, Mistral's native endpoint (its OpenAI-compatible one, under `/openai/v1`, is a public
//! preview). The provider type is [`crate::provider_chat::ChatUpstream`]`<`[`Mistral`]`>`.
//!
//! What it relies on, each with where it was read (`docs.mistral.ai`, its OpenAPI file `openapi.yaml`):
//!
//! - `max_tokens` is the output limit. *Verified 2026-12-05*, `ChatCompletionRequest`.
//! - `reasoning_effort` is a top-level string: `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`; each model
//!   takes some of them (Mistral Large 4: `low`, `medium`, `high`), and another value is a 400 with code `3051`.
//!   *Verified 2026-12-05*, `ReasoningEffort`, "Reasoning" and the "Error glossary".
//! - The request has no `stream_options`, and a field the endpoint does not know is a 422 (`Extra inputs are not
//!   permitted`). *Verified 2026-12-05*, `ChatCompletionRequest` and the "Error glossary". The adapter sends none.
//! - A function tool requires `parameters`. *Verified 2026-12-05*, `Function`. A Responses function tool without them is
//!   sent with an empty object schema, `{"type": "object", "properties": {}}`.
//! - `delta.content` is a string, or a list of typed chunks while the model thinks: a `thinking` chunk whose `thinking` is
//!   a list of `text` chunks, then a list with the closing `thinking` chunk and the first `text` chunk, then strings.
//!   *Verified 2026-12-05*, "Reasoning", streaming section, and `DeltaMessage`.
//! - The finish reasons of a streamed choice are `stop`, `length`, `error` and `tool_calls`. *Verified 2026-12-05*,
//!   `CompletionResponseStreamChoice`. `error` fails the answer. `model_length` (read 2026-12-02, no longer in the schema)
//!   is still read as `length`.
//! - The usage comes on the chunk with the `finish_reason`, with `prompt_tokens_details.cached_tokens`. *Verified
//!   2026-12-05*, "Chat completions" streaming example and `UsageInfo`. Mistral reports no reasoning count.
//! - A tool call's `index` defaults to 0 and its `id` is optional; `arguments` is a string or a JSON object. *Verified
//!   2026-12-05*, `ToolCall` and `FunctionCall`. Two calls that both say index 0 are told apart by their ids.
//! - An error is `{"object": "error", "message", "type", "param", "code", "raw_status_code"}` at the top level, a 401 is
//!   `{"detail": "Invalid API Key"}`, and a 422 is `{"detail": [...]}`. *Verified 2026-12-05*, "Error glossary". Each
//!   becomes OpenAI's shape.
//! - An error after the `200`: *unverified* beyond the `error` finish reason. A chunk with a top-level `error` object
//!   fails the answer.

use serde_json::{Map, Value, json};

use crate::chat::{
    ChatAdapter, Finish, NO_MESSAGE, Unsupported, base_chat_request, detail_error,
    max_output_tokens, nested_error, openai_error, push_text, push_typed_content, reasoning_effort,
    status_error_type, unreadable_error,
};
use crate::event::{Ending, Event};
use crate::provider::UpstreamWire;

/// Mistral AI's dialect of Chat Completions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mistral;

impl ChatAdapter for Mistral {
    fn wire(&self) -> UpstreamWire {
        UpstreamWire::Mistral
    }

    fn request(&self, body: &Map<String, Value>) -> Result<Value, Unsupported> {
        let mut out = base_chat_request(body)?;
        if let Some(limit) = max_output_tokens(body) {
            out.insert("max_tokens".into(), limit);
        }
        if let Some(effort) = reasoning_effort(body) {
            out.insert("reasoning_effort".into(), json!(effort));
        }
        if let Some(tools) = out.get_mut("tools").and_then(Value::as_array_mut) {
            for tool in tools {
                if let Some(function) = tool.get_mut("function").and_then(Value::as_object_mut) {
                    function
                        .entry("parameters")
                        .or_insert_with(|| json!({"type": "object", "properties": {}}));
                }
            }
        }
        Ok(Value::Object(out))
    }

    fn delta_text(&self, delta: &Value, events: &mut Vec<Event>) {
        match delta.get("content") {
            Some(Value::Array(parts)) => push_typed_content(parts, events),
            _ => push_text(delta, events),
        }
    }

    fn finish(&self, reason: &str) -> (Finish, &'static str) {
        match reason {
            "stop" => (Finish::Ended(Ending::Completed), "stop"),
            "tool_calls" => (Finish::Ended(Ending::Completed), "tool_calls"),
            "length" | "model_length" => (Finish::Ended(Ending::Length), "length"),
            "error" => (Finish::Failed, "error"),
            _ => (Finish::Ended(Ending::Incomplete), "incomplete"),
        }
    }

    fn loose_tool_calls(&self) -> bool {
        true
    }

    fn error_body(&self, status: u16, body: &[u8]) -> Option<Value> {
        let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        if parsed.get("object").and_then(Value::as_str) == Some("error") {
            let code = match parsed.get("code") {
                Some(Value::String(code)) => json!(code),
                Some(Value::Number(code)) => json!(code.to_string()),
                _ => Value::Null,
            };
            return Some(openai_error(
                parsed
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or(NO_MESSAGE),
                parsed
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_else(|| status_error_type(status)),
                parsed
                    .get("param")
                    .filter(|p| p.is_string())
                    .cloned()
                    .unwrap_or(Value::Null),
                code,
            ));
        }
        Some(
            detail_error(status, &parsed)
                .or_else(|| nested_error(status, &parsed))
                .unwrap_or_else(|| unreadable_error(status)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_without_parameters_gets_an_empty_schema_and_no_usage_option_is_sent() {
        let body = json!({"model": "m", "input": "hi", "max_output_tokens": 9, "reasoning": {"effort": "high"},
            "tools": [{"type": "function", "name": "now"}, {"type": "function", "name": "get", "parameters": {"type": "object", "required": ["a"]}}]});
        let request = Mistral.request(body.as_object().unwrap()).unwrap();
        assert_eq!(
            request["tools"][0]["function"]["parameters"],
            json!({"type": "object", "properties": {}})
        );
        assert_eq!(
            request["tools"][1]["function"]["parameters"]["required"],
            json!(["a"])
        );
        assert_eq!(
            (
                request["max_tokens"].clone(),
                request["reasoning_effort"].clone()
            ),
            (json!(9), json!("high"))
        );
        assert!(request.get("stream_options").is_none());
    }

    #[test]
    fn mistral_s_three_error_shapes_read_as_openai_s() {
        let native = br#"{"object":"error","message":"Rate limit exceeded","type":"rate_limited","param":null,"code":"1300","raw_status_code":429}"#;
        assert_eq!(
            Mistral.error_body(429, native).unwrap(),
            json!({"error": {"message": "Rate limit exceeded", "type": "rate_limited", "param": null, "code": "1300"}})
        );
        let key = br#"{"detail": "Invalid API Key"}"#;
        assert_eq!(
            Mistral.error_body(401, key).unwrap()["error"]["type"],
            "authentication_error"
        );
        let invalid = br#"{"detail":[{"loc":["body","store"],"msg":"Extra inputs are not permitted","type":"extra_forbidden"}]}"#;
        let error = Mistral.error_body(422, invalid).unwrap();
        assert_eq!(error["error"]["param"], "store");
    }

    #[test]
    fn an_error_finish_reason_fails_the_answer() {
        assert_eq!(Mistral.finish("error").0, Finish::Failed);
        assert_eq!(
            Mistral.finish("model_length"),
            (Finish::Ended(Ending::Length), "length")
        );
    }
}

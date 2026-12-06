//! DeepInfra's adapter (ADR-AG-0005): `upstreamWire: deepinfra`, `POST {baseUrl}/chat/completions` with `baseUrl`
//! `https://api.deepinfra.com/v1/openai`. The provider type is [`crate::provider_chat::ChatUpstream`]`<`[`DeepInfra`]`>`.
//!
//! What it relies on, each with where it was read:
//!
//! - `max_tokens` is the output limit; the request schema has no `max_completion_tokens`. *Verified 2026-12-05*, DeepInfra's
//!   API reference, "Openai Chat Completions" (`docs.deepinfra.com/api-reference/chat-completions/openai-chat-completions`).
//! - `reasoning_effort` is a top-level string: `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`. *Verified
//!   2026-12-05*, the same reference and the "Reasoning Models" guide.
//! - `stream_options.include_usage` is accepted and defaults to true. *Verified 2026-12-05*, the same reference
//!   (`StreamOptions`). The adapter sends it anyway, so the usage does not depend on the default.
//! - The usage comes on the last chunk before `[DONE]`, the one with the `finish_reason`. *Verified 2026-12-05*, the
//!   "Streaming" guide. A separate usage chunk with no choice is read too.
//! - `usage.prompt_tokens_details.cached_tokens` and `cache_write_tokens`, both part of `prompt_tokens`. *Verified
//!   2026-12-05*, the "Prompt Caching" and "Prompt Cache Retention" guides.
//! - The reasoning text is `reasoning_content`, in the final message and in each streaming delta. *Verified 2026-12-05*,
//!   the "Microsoft Agent Framework" integration guide.
//! - The finish reasons are OpenAI's (`stop`, `length`, `tool_calls`, `content_filter`). *Unverified*: the docs show only
//!   `stop`.
//! - An error is OpenAI's shape (`{"error": {"message", "type", "param", "code"}}`, the 429 `engine_overloaded` example,
//!   *verified 2026-12-05*, the "Chat Completions" guide), or a validation error `{"detail": [{"loc", "msg", "type"}]}`
//!   with status 422 (*verified 2026-12-05*, `HTTPValidationError` in the API reference).
//! - An error after the `200`: *unverified*. A chunk with a top-level `error` object fails the answer.
//! - Tool calls stream as OpenAI's: `index`, then `id` and `name` once, then `arguments` in pieces. *Unverified*: the
//!   "Tool Calling" guide says streaming is supported and shows only a whole answer.
//! - A DeepSeek model refuses a request that carries `tools` when an earlier assistant message has no `reasoning_content`
//!   (HTTP 400; DeepSeek's "Thinking Mode" guide, *verified 2026-12-06* as DeepSeek's own API rule, and *unverified* as
//!   DeepInfra's text: the 400 of 2026-12-06 05:12Z matches it). The adapter sends the history's reasoning back under
//!   `reasoning_content`, on the assistant message that follows it.
//! - A `developer` message is refused with 422 by DeepSeek models. *Verified 2026-12-05*, the "Pi" integration guide. The
//!   shared request sends a Responses `developer` message as `system`, so none is sent.

use serde_json::{Map, Value, json};

use crate::chat::{
    ChatAdapter, Unsupported, base_chat_request_replaying_reasoning, detail_error,
    max_output_tokens, nested_error, push_reasoning, push_text, reasoning_effort, unreadable_error,
};
use crate::event::Event;
use crate::provider::UpstreamWire;

/// DeepInfra's dialect of Chat Completions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeepInfra;

impl ChatAdapter for DeepInfra {
    fn wire(&self) -> UpstreamWire {
        UpstreamWire::DeepInfra
    }

    fn request(&self, body: &Map<String, Value>) -> Result<Value, Unsupported> {
        let mut out = base_chat_request_replaying_reasoning(body, "reasoning_content")?;
        out.insert("stream_options".into(), json!({"include_usage": true}));
        if let Some(limit) = max_output_tokens(body) {
            out.insert("max_tokens".into(), limit);
        }
        if let Some(effort) = reasoning_effort(body) {
            out.insert("reasoning_effort".into(), json!(effort));
        }
        Ok(Value::Object(out))
    }

    fn delta_text(&self, delta: &Value, events: &mut Vec<Event>) {
        push_text(delta, events);
        push_reasoning(delta, &["reasoning_content"], events);
    }

    fn error_body(&self, status: u16, body: &[u8]) -> Option<Value> {
        let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        Some(
            nested_error(status, &parsed)
                .or_else(|| detail_error(status, &parsed))
                .unwrap_or_else(|| unreadable_error(status)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::ChatDecoder;
    use crate::event::Ending;

    #[test]
    fn the_request_names_the_limit_the_effort_and_the_usage_option_deepinfra_s_way() {
        let body = json!({"model": "m", "input": "hi", "max_output_tokens": 9, "reasoning": {"effort": "max"}});
        let request = DeepInfra.request(body.as_object().unwrap()).unwrap();
        assert_eq!(request["max_tokens"], 9);
        assert_eq!(request["reasoning_effort"], "max");
        assert_eq!(request["stream_options"], json!({"include_usage": true}));
        assert!(
            request.get("reasoning").is_none() && request.get("max_completion_tokens").is_none()
        );
    }

    #[test]
    fn the_reasoning_of_the_history_goes_back_on_the_assistant_message_that_follows_it() {
        let body = json!({"model": "m", "input": [
            {"role": "user", "content": "hi"},
            {"type": "reasoning", "summary": [{"type": "summary_text", "text": "think"}]},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "hello"}]},
            {"type": "reasoning", "summary": [{"type": "summary_text", "text": "call"}]},
            {"type": "function_call", "call_id": "c1", "name": "f", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": "ok"},
            {"role": "user", "content": "again"}]});
        let request = DeepInfra.request(body.as_object().unwrap()).unwrap();
        let messages = request["messages"].as_array().unwrap();
        assert_eq!(messages[1]["reasoning_content"], "think");
        assert_eq!(messages[2]["reasoning_content"], "call");
        assert!(messages[3].get("reasoning_content").is_none());
        assert!(messages[4].get("reasoning_content").is_none());
    }

    #[test]
    fn a_validation_error_and_an_openai_error_both_read_as_openai_s_shape() {
        let detail = br#"{"detail":[{"loc":["body","messages",0,"role"],"msg":"Input should be 'system'","type":"literal_error"}]}"#;
        let error = DeepInfra.error_body(422, detail).unwrap();
        assert_eq!(error["error"]["message"], "Input should be 'system'");
        assert_eq!(error["error"]["type"], "invalid_request_error");
        assert_eq!(error["error"]["param"], "role");
        let busy = br#"{"error":{"message":"Model busy, retry later","type":"invalid_request_error","param":null,"code":"engine_overloaded"}}"#;
        let error = DeepInfra.error_body(429, busy).unwrap();
        assert_eq!(error["error"]["code"], "engine_overloaded");
        assert_eq!(
            DeepInfra.error_body(502, b"<html>").unwrap()["error"]["type"],
            "api_error"
        );
    }

    #[test]
    fn reasoning_content_is_read_and_reasoning_is_not() {
        let mut decoder = ChatDecoder::with(DeepInfra);
        let mut events = decoder.feed(br#"{"id":"c","choices":[{"delta":{"reasoning_content":"think","reasoning":"not this"}}]}"#);
        events.extend(decoder.feed(br#"{"id":"c","choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":1}}"#));
        events.extend(decoder.feed(b"[DONE]"));
        assert_eq!(events[1], Event::Reasoning("think".into()));
        assert!(
            matches!(events.last(), Some(Event::Done { ending: Ending::Completed, meta }) if meta.usage.is_some())
        );
    }
}

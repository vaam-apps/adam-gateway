//! OpenRouter's adapter (ADR-AG-0005): `upstreamWire: openrouter`, `POST {baseUrl}/chat/completions` with `baseUrl`
//! `https://openrouter.ai/api/v1`. The provider type is [`crate::provider_chat::ChatUpstream`]`<`[`OpenRouter`]`>`.
//!
//! What it relies on, each with where it was read (`openrouter.ai/docs`):
//!
//! - The effort goes as `reasoning: {"effort": ...}`, one of `max`, `xhigh`, `high`, `medium`, `low`, `minimal`, `none`.
//!   *Verified 2026-12-05*, "Reasoning Tokens". (A top-level `reasoning_effort` is also listed in "Parameters"; the
//!   adapter sends the object, the form the reasoning guide documents.)
//! - `max_tokens` is the output limit (`max_completion_tokens` is an alias with the same meaning). *Verified 2026-12-05*,
//!   "Parameters".
//! - The usage is always sent, on a last chunk before `[DONE]`; `stream_options.include_usage` is deprecated and has no
//!   effect, so the adapter sends none. *Verified 2026-12-05*, "Usage Accounting" and "Streaming".
//! - That usage chunk has one choice with an empty `delta` that repeats the `finish_reason`, not OpenAI's empty `choices`.
//!   *Verified 2026-12-05*, "Streaming". The decoder takes the reason again; it is the same one.
//! - `usage.prompt_tokens_details.cached_tokens` (read from the cache) and `cache_write_tokens` (written to it), and
//!   `completion_tokens_details.reasoning_tokens`. *Verified 2026-12-05*, "Usage Accounting". That `cache_write_tokens` is
//!   part of `prompt_tokens` is *unverified*. `cost` is OpenRouter's price; the gateway does not read it.
//! - The finish reason is normalised to `tool_calls`, `stop`, `length`, `content_filter` or `error`; the raw one is in
//!   `native_finish_reason`, which the adapter does not read. *Verified 2026-12-05*, "API Reference: Overview".
//! - Reasoning text comes in `delta.reasoning` (a string) and in `delta.reasoning_details` (items of type
//!   `reasoning.text` with `text`, `reasoning.summary` with `summary`, `reasoning.encrypted` with `data`). *Verified
//!   2026-12-05*, "Reasoning Tokens". The details are read only when no string came, so the same text is never read twice.
//! - SSE comments such as `: OPENROUTER PROCESSING` keep the connection alive. *Verified 2026-12-05*, "Streaming". The SSE
//!   reader reads only `data:` lines.
//! - An error before the stream is `{"error": {"code": <HTTP status>, "message", "metadata"?}}`, with `metadata.error_type`
//!   naming the kind. *Verified 2026-12-05*, "Errors and debugging". The adapter keeps the message, sets `code` to
//!   `error_type`, and drops `metadata` (it can quote the flagged input).
//! - An error after the `200` is a chunk with a top-level `error` and a choice with `finish_reason: "error"`, and the
//!   stream ends. *Verified 2026-12-05*, "Streaming". The answer fails.
//! - The `HTTP-Referer` and `X-OpenRouter-Title` headers are optional and only list an app in OpenRouter's rankings.
//!   *Verified 2026-12-05*, "App Attribution". The adapter sends neither.
//! - Tool calls stream as OpenAI's (`index`, `id`, `function.name`, `function.arguments` in pieces). *Unverified*: the
//!   "Tool Calling Best Practices" streaming example uses the Responses API.

use serde_json::{Map, Value, json};

use crate::chat::{
    ChatAdapter, Finish, NO_MESSAGE, Unsupported, base_chat_request, max_output_tokens,
    openai_error, push_reasoning, push_reasoning_details, push_text, reasoning_effort,
    status_error_type, unreadable_error,
};
use crate::event::{Ending, Event};
use crate::provider::UpstreamWire;

/// OpenRouter's dialect of Chat Completions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenRouter;

impl ChatAdapter for OpenRouter {
    fn wire(&self) -> UpstreamWire {
        UpstreamWire::OpenRouter
    }

    fn request(&self, body: &Map<String, Value>) -> Result<Value, Unsupported> {
        let mut out = base_chat_request(body)?;
        if let Some(limit) = max_output_tokens(body) {
            out.insert("max_tokens".into(), limit);
        }
        if let Some(effort) = reasoning_effort(body) {
            out.insert("reasoning".into(), json!({"effort": effort}));
        }
        Ok(Value::Object(out))
    }

    fn delta_text(&self, delta: &Value, events: &mut Vec<Event>) {
        push_text(delta, events);
        if !push_reasoning(delta, &["reasoning"], events) {
            push_reasoning_details(delta, events);
        }
    }

    fn finish(&self, reason: &str) -> (Finish, &'static str) {
        match reason {
            "stop" => (Finish::Ended(Ending::Completed), "stop"),
            "tool_calls" => (Finish::Ended(Ending::Completed), "tool_calls"),
            "length" => (Finish::Ended(Ending::Length), "length"),
            "content_filter" => (Finish::Ended(Ending::Incomplete), "content_filter"),
            "error" => (Finish::Failed, "error"),
            _ => (Finish::Ended(Ending::Incomplete), "incomplete"),
        }
    }

    fn error_body(&self, status: u16, body: &[u8]) -> Option<Value> {
        let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let Some(error) = parsed.get("error").filter(|e| e.is_object()) else {
            return Some(unreadable_error(status));
        };
        let kind = error
            .get("metadata")
            .and_then(|m| m.get("error_type"))
            .and_then(Value::as_str)
            .map_or(Value::Null, |k| json!(k));
        Some(openai_error(
            error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or(NO_MESSAGE),
            status_error_type(status),
            Value::Null,
            kind,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::ChatDecoder;

    #[test]
    fn the_effort_is_an_object_and_no_usage_option_is_sent() {
        let body = json!({"model": "m", "input": "hi", "max_output_tokens": 9, "reasoning": {"effort": "xhigh"}});
        let request = OpenRouter.request(body.as_object().unwrap()).unwrap();
        assert_eq!(request["reasoning"], json!({"effort": "xhigh"}));
        assert_eq!(request["max_tokens"], 9);
        assert!(
            request.get("stream_options").is_none() && request.get("reasoning_effort").is_none()
        );
    }

    #[test]
    fn an_error_keeps_its_message_and_names_its_kind_and_drops_the_metadata() {
        let body = br#"{"error":{"code":403,"message":"Input flagged","metadata":{"error_type":"moderation","reasons":["x"],"flagged_input":"secret text"}}}"#;
        let error = OpenRouter.error_body(403, body).unwrap();
        assert_eq!(
            error,
            json!({"error": {"message": "Input flagged", "type": "permission_error", "param": null, "code": "moderation"}})
        );
        assert!(!error.to_string().contains("secret text"));
    }

    #[test]
    fn reasoning_content_is_not_openrouter_s_field() {
        let mut decoder = ChatDecoder::with(OpenRouter);
        let events = decoder.feed(br#"{"id":"o","choices":[{"delta":{"reasoning_content":"no","reasoning_details":[{"type":"reasoning.encrypted","data":"x"}]}}]}"#);
        assert!(events.iter().all(|e| !matches!(e, Event::Reasoning(_))));
    }
}

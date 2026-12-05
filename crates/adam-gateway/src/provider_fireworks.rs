//! Fireworks AI's adapter (ADR-AG-0005): `upstreamWire: fireworks`, `POST {baseUrl}/chat/completions` with `baseUrl`
//! `https://api.fireworks.ai/inference/v1`. The provider type is [`crate::provider_chat::ChatUpstream`]`<`[`Fireworks`]`>`.
//!
//! What it relies on, each with where it was read (`docs.fireworks.ai`):
//!
//! - `max_tokens` is the output limit; `max_completion_tokens` is an alias that cannot be sent with it. *Verified
//!   2026-12-05*, "Create Chat Completion" (`api-reference/post-chatcompletions`).
//! - `reasoning_effort` is a top-level string: `low`, `medium`, `high`, `xhigh`, `max`, `none` or `adaptive` (an integer
//!   or a boolean too). *Verified 2026-12-05*, the same reference. `minimal` is not in the list; the adapter sends the
//!   caller's value as it is, and a value a model refuses comes back as Fireworks' own error.
//! - The usage comes in a stream by default, with no `stream_options`. *Verified 2026-12-05*, the same reference
//!   (`StreamOptions.include_usage`) and "OpenAI compatibility". The two pages disagree on where: the reference says a
//!   separate last chunk with empty `choices`, the compatibility page shows it on the chunk with the `finish_reason`. The
//!   decoder reads either.
//! - `usage.prompt_tokens_details.cached_tokens`, and the reasoning count in `completion_tokens_details.reasoning_tokens`
//!   or `output_tokens_details.reasoning_tokens`. *Verified 2026-12-05*, `UsageInfo` in the same reference. The adapter
//!   reads the second when the first is missing.
//! - The reasoning text is `reasoning_content` on each delta. *Verified 2026-12-05*, "Reasoning" and `DeltaMessage`.
//! - The finish reasons of a streamed choice are `stop`, `length`, `function_call` and `tool_calls`. *Verified
//!   2026-12-05*, `ChatCompletionResponseStreamChoice`. `function_call` is a tool call, as `tool_calls` is.
//! - Tool calls stream with `index`, then `id` and `name`, then `arguments` in pieces. *Verified 2026-12-05*, "Tool
//!   calling", streaming example.
//! - The error body's shape is *unverified*: "Inference error codes" lists the statuses only. The adapter reads OpenAI's
//!   shape (`{"error": {...}}` or `{"error": "text"}`) and a validation error (`{"detail": ...}`).
//! - An error after the `200`: *unverified*. A chunk with a top-level `error` object fails the answer.

use serde_json::{Map, Value, json};

use crate::chat::{
    ChatAdapter, Finish, Unsupported, base_chat_request, detail_error, max_output_tokens,
    nested_error, push_reasoning, push_text, reasoning_effort, unreadable_error,
};
use crate::event::{Ending, Event};
use crate::provider::UpstreamWire;
use crate::tokens::Usage;

/// Fireworks AI's dialect of Chat Completions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fireworks;

impl ChatAdapter for Fireworks {
    fn wire(&self) -> UpstreamWire {
        UpstreamWire::Fireworks
    }

    fn request(&self, body: &Map<String, Value>) -> Result<Value, Unsupported> {
        let mut out = base_chat_request(body)?;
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

    fn finish(&self, reason: &str) -> (Finish, &'static str) {
        match reason {
            "stop" => (Finish::Ended(Ending::Completed), "stop"),
            "tool_calls" | "function_call" => (Finish::Ended(Ending::Completed), "tool_calls"),
            "length" => (Finish::Ended(Ending::Length), "length"),
            _ => (Finish::Ended(Ending::Incomplete), "incomplete"),
        }
    }

    fn usage(&self, usage: &Value) -> Option<Usage> {
        let mut read = Usage::from_chat(usage)?;
        if read.reasoning_tokens.is_none() {
            read.reasoning_tokens = usage
                .get("output_tokens_details")
                .and_then(|d| d.get("reasoning_tokens"))
                .and_then(Value::as_u64)
                .map(|r| r.min(read.output_tokens));
        }
        Some(read)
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

    #[test]
    fn the_request_has_no_usage_option_and_the_effort_as_it_came() {
        let body = json!({"model": "m", "input": "hi", "max_output_tokens": 9, "reasoning": {"effort": "high"}});
        let request = Fireworks.request(body.as_object().unwrap()).unwrap();
        assert_eq!(request["max_tokens"], 9);
        assert_eq!(request["reasoning_effort"], "high");
        assert!(
            request.get("stream_options").is_none()
                && request.get("max_completion_tokens").is_none()
        );
    }

    #[test]
    fn the_reasoning_count_may_be_under_output_tokens_details() {
        let usage = Fireworks
            .usage(
                &json!({"prompt_tokens": 10, "completion_tokens": 6, "total_tokens": 16,
                "output_tokens_details": {"reasoning_tokens": 4}}),
            )
            .unwrap();
        assert_eq!(usage.reasoning_tokens, Some(4));
        let usage = Fireworks
            .usage(&json!({"prompt_tokens": 10, "completion_tokens": 6, "total_tokens": 16,
                "completion_tokens_details": {"reasoning_tokens": 3}, "output_tokens_details": {"reasoning_tokens": 4}}))
            .unwrap();
        assert_eq!(usage.reasoning_tokens, Some(3));
    }

    #[test]
    fn function_call_is_a_tool_call() {
        assert_eq!(
            Fireworks.finish("function_call"),
            (Finish::Ended(Ending::Completed), "tool_calls")
        );
    }
}

//! Together AI's adapter (ADR-AG-0005): `upstreamWire: together`, `POST {baseUrl}/chat/completions` with `baseUrl`
//! `https://api.together.ai/v1`. The provider type is [`crate::provider_chat::ChatUpstream`]`<`[`Together`]`>`.
//!
//! What it relies on, each with where it was read (`docs.together.ai`):
//!
//! - `max_tokens` is the output limit. *Verified 2026-12-05*, "Create chat completion" (`reference/chat-completions`).
//! - `reasoning_effort` takes `low`, `medium` and `high`, and works on GPT-OSS models; a hybrid model turns its reasoning
//!   off with `reasoning: {"enabled": false}`. *Verified 2026-12-05*, the same reference, "OpenAI compatibility" and
//!   "Reasoning". So an effort of `none` goes as `reasoning: {"enabled": false}`, and any other effort as
//!   `reasoning_effort`, as it came (a value a model refuses comes back as Together's own error).
//! - The request schema has no `stream_options`, and Together sends a last usage-only chunk with empty `choices`.
//!   *Verified 2026-12-05*, the same reference and the GLM and Kimi quickstarts. The adapter sends no `stream_options`.
//! - The cached count is `usage.prompt_tokens_details.cached_tokens` on reasoning models and a flat `usage.cached_tokens`
//!   on some others; the reasoning count is `completion_tokens_details.reasoning_tokens`. *Verified 2026-12-05*, "OpenAI
//!   compatibility" and "Prompt caching". Both cached forms are read.
//! - The reasoning text is in `reasoning` or `reasoning_content` on the delta, depending on the model. *Verified
//!   2026-12-05*, "Reasoning" and `ChatCompletionChunk`. Both are read, the first one that has text.
//! - The finish reasons are `stop`, `eos`, `length`, `tool_calls` and `function_call`. *Verified 2026-12-05*,
//!   `FinishReason`. `eos` is a stop; `function_call` is a tool call.
//! - A streamed chunk in one of Together's examples carries `finish_reason` at the top level, beside `choices`. *Verified
//!   2026-12-05*, the cURL example of "Reasoning". The adapter reads the choice's and falls back to the top-level one.
//! - An error is OpenAI's shape, `{"error": {"message", "type", "code"}}`, with Together's own `type` and `code` values.
//!   *Verified 2026-12-05*, "OpenAI compatibility". `param` is filled with `null` when it is missing.
//! - An error after the `200`: *unverified*. A chunk with a top-level `error` object fails the answer.
//! - DeepSeek-R1 writes its reasoning inside `<think>` tags in `content`. *Verified 2026-12-05*, "Reasoning". The adapter
//!   does not split it: the text reaches the caller as answer text. Together lists that model for dedicated inference only.
//! - Tool calls stream as OpenAI's. *Unverified*: the function-calling guides show whole answers.

use serde_json::{Map, Value, json};

use crate::chat::{
    ChatAdapter, Finish, Unsupported, base_chat_request, first_choice, max_output_tokens,
    nested_error, push_reasoning, push_text, reasoning_effort, unreadable_error,
};
use crate::event::{Ending, Event};
use crate::provider::UpstreamWire;

/// Together AI's dialect of Chat Completions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Together;

impl ChatAdapter for Together {
    fn wire(&self) -> UpstreamWire {
        UpstreamWire::Together
    }

    fn request(&self, body: &Map<String, Value>) -> Result<Value, Unsupported> {
        let mut out = base_chat_request(body)?;
        if let Some(limit) = max_output_tokens(body) {
            out.insert("max_tokens".into(), limit);
        }
        match reasoning_effort(body) {
            Some("none") => {
                out.insert("reasoning".into(), json!({"enabled": false}));
            }
            Some(effort) => {
                out.insert("reasoning_effort".into(), json!(effort));
            }
            None => {}
        }
        Ok(Value::Object(out))
    }

    fn delta_text(&self, delta: &Value, events: &mut Vec<Event>) {
        push_text(delta, events);
        push_reasoning(delta, &["reasoning", "reasoning_content"], events);
    }

    fn finish_reason(&self, chunk: &Value) -> Option<String> {
        first_choice(chunk)
            .and_then(|c| c.get("finish_reason"))
            .and_then(Value::as_str)
            .or_else(|| chunk.get("finish_reason").and_then(Value::as_str))
            .map(str::to_owned)
    }

    fn finish(&self, reason: &str) -> (Finish, &'static str) {
        match reason {
            "stop" | "eos" => (Finish::Ended(Ending::Completed), "stop"),
            "tool_calls" | "function_call" => (Finish::Ended(Ending::Completed), "tool_calls"),
            "length" => (Finish::Ended(Ending::Length), "length"),
            _ => (Finish::Ended(Ending::Incomplete), "incomplete"),
        }
    }

    fn error_body(&self, status: u16, body: &[u8]) -> Option<Value> {
        let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        Some(nested_error(status, &parsed).unwrap_or_else(|| unreadable_error(status)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::ChatDecoder;

    #[test]
    fn none_turns_reasoning_off_and_another_effort_is_reasoning_effort() {
        let off = json!({"model": "m", "input": "hi", "reasoning": {"effort": "none"}});
        let request = Together.request(off.as_object().unwrap()).unwrap();
        assert_eq!(request["reasoning"], json!({"enabled": false}));
        assert!(request.get("reasoning_effort").is_none());
        let high = json!({"model": "m", "input": "hi", "reasoning": {"effort": "high"}, "max_output_tokens": 5});
        let request = Together.request(high.as_object().unwrap()).unwrap();
        assert_eq!(request["reasoning_effort"], "high");
        assert_eq!(request["max_tokens"], 5);
        assert!(request.get("stream_options").is_none());
    }

    #[test]
    fn eos_is_a_stop_and_a_top_level_finish_reason_is_read() {
        let mut decoder = ChatDecoder::with(Together);
        let mut events = decoder.feed(
            br#"{"id":"t","choices":[{"index":0,"delta":{"content":"a"}}],"finish_reason":null}"#,
        );
        events.extend(decoder.feed(
            br#"{"id":"t","choices":[{"index":0,"delta":{"content":"b"}}],"finish_reason":"eos"}"#,
        ));
        events.extend(decoder.finish());
        assert!(
            matches!(events.last(), Some(Event::Done { ending: Ending::Completed, meta }) if meta.finish_reasons == ["stop"])
        );
    }
}

//! The Anthropic Messages wire, toward a provider (ADR-0058, amended 2026-12-02): a Responses request becomes
//! a Messages request, and the Messages event stream becomes the gateway's [`Event`]s. The Responses answer is
//! rendered from the events by `chat.rs`'s renderer, as for every adapter.
//!
//! Anthropic's facts were read on 2026-12-02 and are in ADR-0058 with their sources. Two things are not the
//! shape of the other wires: `max_tokens` is required, and `usage.input_tokens` counts only the tokens after
//! the last cache breakpoint, so the gateway's input count is the sum of the three input fields.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::chat::Unsupported;
use crate::event::{Ending, Event, WireDecoder};
use crate::tokens::{ResponseMeta, Usage};

/// How the key goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Auth {
    /// `x-api-key: KEY`, Anthropic's long-standing header. The overview page read on 2026-12-02 calls it a
    /// legacy fallback.
    #[default]
    XApiKey,
    /// `Authorization: Bearer KEY`, the form that page lists first.
    Bearer,
}

/// Whether to ask for thinking.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Thinking {
    /// Send no `thinking` field.
    #[default]
    Default,
    /// `{"type": "adaptive", "display": "summarized"}` when the call asks for a reasoning effort, so the
    /// summary comes back as reasoning text (Claude 5 models default to `omitted`).
    Adaptive,
}

/// What differs per Anthropic provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnthropicSettings {
    /// The `anthropic-version` header.
    pub version: String,
    /// How the key goes.
    pub auth: Auth,
    /// `max_tokens` when the call names none (the API requires it).
    pub default_max_tokens: u64,
    /// Whether to ask for thinking.
    pub thinking: Thinking,
}

impl Default for AnthropicSettings {
    fn default() -> Self {
        Self {
            version: "2026-10-21".to_owned(),
            auth: Auth::default(),
            default_max_tokens: 8192,
            thinking: Thinking::default(),
        }
    }
}

fn blocks(role: &str, content: &Value) -> Result<Vec<Value>, Unsupported> {
    match content {
        Value::String(text) => Ok(vec![json!({"type": "text", "text": text})]),
        Value::Array(parts) => {
            let mut out = Vec::new();
            for part in parts {
                match part.get("type").and_then(Value::as_str) {
                    Some("input_text" | "output_text" | "text") => {
                        let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                        out.push(json!({"type": "text", "text": text}));
                    }
                    Some("input_image") if role == "user" => {
                        let url = part
                            .get("image_url")
                            .and_then(Value::as_str)
                            .ok_or("an input_image without an image_url")?;
                        if let Some(rest) = url.strip_prefix("data:")
                            && let Some((media, data)) = rest.split_once(";base64,")
                        {
                            out.push(json!({"type": "image", "source": {"type": "base64", "media_type": media, "data": data}}));
                        } else {
                            out.push(
                                json!({"type": "image", "source": {"type": "url", "url": url}}),
                            );
                        }
                    }
                    _ => return Err("an input content part this provider's wire cannot carry"),
                }
            }
            Ok(out)
        }
        _ => Err("a message with no content"),
    }
}

/// Add `blocks` as a turn of `role`, merged into the last turn when it has the same role (the Messages API
/// takes alternating turns).
fn push_turn(messages: &mut Vec<Value>, role: &str, mut new: Vec<Value>) {
    if let Some(last) = messages.last_mut()
        && last["role"] == role
        && let Some(content) = last.get_mut("content").and_then(Value::as_array_mut)
    {
        content.append(&mut new);
    } else {
        messages.push(json!({"role": role, "content": new}));
    }
}

/// A Responses request as a Messages request (always streamed).
///
/// # Errors
/// [`Unsupported`] for what Messages has no place for: server-held state, hosted tools, structured output.
pub fn to_messages_request(
    body: &Map<String, Value>,
    settings: &AnthropicSettings,
) -> Result<Value, Unsupported> {
    for key in ["previous_response_id", "conversation", "background"] {
        if body
            .get(key)
            .is_some_and(|v| !v.is_null() && *v != json!(false))
        {
            return Err(
                "server-held state (`previous_response_id`, `conversation`, `background`) needs a Responses upstream",
            );
        }
    }
    if body
        .get("text")
        .and_then(|t| t.get("format"))
        .and_then(|f| f.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|t| t != "text")
    {
        return Err("a structured-output format (not read in Anthropic's docs on 2026-12-02)");
    }
    let mut system: Vec<String> = Vec::new();
    if let Some(text) = body.get("instructions").and_then(Value::as_str) {
        system.push(text.to_owned());
    }
    let mut messages: Vec<Value> = Vec::new();
    match body.get("input") {
        Some(Value::String(text)) => {
            push_turn(
                &mut messages,
                "user",
                vec![json!({"type": "text", "text": text})],
            );
        }
        Some(Value::Array(items)) => {
            for item in items {
                match item
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("message")
                {
                    "message" => {
                        let role = item.get("role").and_then(Value::as_str).unwrap_or("");
                        let content = item.get("content").ok_or("a message with no content")?;
                        match role {
                            "system" | "developer" => {
                                for block in blocks("system", content)? {
                                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                                        system.push(text.to_owned());
                                    }
                                }
                            }
                            "user" | "assistant" => {
                                push_turn(&mut messages, role, blocks(role, content)?);
                            }
                            _ => return Err("a message with no usable role"),
                        }
                    }
                    "function_call" => {
                        let arguments = item
                            .get("arguments")
                            .and_then(Value::as_str)
                            .unwrap_or("{}");
                        let input: Value = serde_json::from_str(arguments)
                            .ok()
                            .filter(Value::is_object)
                            .ok_or("a function_call whose arguments are not a JSON object")?;
                        push_turn(
                            &mut messages,
                            "assistant",
                            vec![json!({"type": "tool_use",
                            "id": item.get("call_id").cloned().unwrap_or(Value::Null),
                            "name": item.get("name").cloned().unwrap_or(Value::Null), "input": input})],
                        );
                    }
                    "function_call_output" => {
                        let output = match item.get("output") {
                            Some(Value::String(text)) => text.clone(),
                            Some(other) => other.to_string(),
                            None => String::new(),
                        };
                        push_turn(
                            &mut messages,
                            "user",
                            vec![json!({"type": "tool_result",
                            "tool_use_id": item.get("call_id").cloned().unwrap_or(Value::Null), "content": output})],
                        );
                    }
                    // A thinking block cannot be replayed without its signature, which a Responses client never holds.
                    "reasoning" => {}
                    _ => return Err("an input item this provider's wire cannot carry"),
                }
            }
        }
        _ => return Err("`input` is missing"),
    }

    let mut out = Map::new();
    out.insert(
        "model".into(),
        body.get("model").cloned().unwrap_or(Value::Null),
    );
    out.insert("messages".into(), Value::Array(messages));
    out.insert("stream".into(), Value::Bool(true));
    out.insert(
        "max_tokens".into(),
        body.get("max_output_tokens")
            .filter(|v| v.is_u64())
            .cloned()
            .unwrap_or_else(|| json!(settings.default_max_tokens)),
    );
    if !system.is_empty() {
        out.insert("system".into(), json!(system.join("\n\n")));
    }
    for key in ["temperature", "top_p"] {
        if let Some(value) = body.get(key).filter(|v| !v.is_null()) {
            out.insert(key.into(), value.clone());
        }
    }
    let effort = body
        .get("reasoning")
        .and_then(|r| r.get("effort"))
        .and_then(Value::as_str);
    if let Some(effort) = effort {
        // The Messages scale is low, medium, high, xhigh, max; `minimal` is the nearest to `low`, and `none`
        // asks for nothing.
        let mapped = match effort {
            "minimal" | "low" => Some("low"),
            "medium" => Some("medium"),
            "high" => Some("high"),
            "xhigh" => Some("xhigh"),
            "max" => Some("max"),
            _ => None,
        };
        if let Some(mapped) = mapped {
            out.insert("output_config".into(), json!({"effort": mapped}));
            if settings.thinking == Thinking::Adaptive {
                out.insert(
                    "thinking".into(),
                    json!({"type": "adaptive", "display": "summarized"}),
                );
            }
        }
    }
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        let mut converted = Vec::new();
        for tool in tools {
            if tool.get("type").and_then(Value::as_str) != Some("function") {
                return Err("a hosted tool (only function tools cross to Messages)");
            }
            let mut converted_tool = Map::new();
            converted_tool.insert(
                "name".into(),
                tool.get("name").cloned().unwrap_or(Value::Null),
            );
            if let Some(description) = tool.get("description") {
                converted_tool.insert("description".into(), description.clone());
            }
            converted_tool.insert(
                "input_schema".into(),
                tool.get("parameters")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object"})),
            );
            converted.push(Value::Object(converted_tool));
        }
        if !converted.is_empty() {
            out.insert("tools".into(), Value::Array(converted));
        }
    }
    match body.get("tool_choice") {
        Some(Value::String(choice)) => {
            let mapped = match choice.as_str() {
                "auto" => "auto",
                "required" => "any",
                "none" => "none",
                _ => return Err("a tool_choice this provider's wire cannot carry"),
            };
            out.insert("tool_choice".into(), json!({"type": mapped}));
        }
        Some(Value::Object(choice))
            if choice.get("type").and_then(Value::as_str) == Some("function") =>
        {
            out.insert(
                "tool_choice".into(),
                json!({"type": "tool", "name": choice.get("name").cloned().unwrap_or(Value::Null)}),
            );
        }
        Some(Value::Null) | None => {}
        Some(_) => return Err("a tool_choice this provider's wire cannot carry"),
    }
    Ok(Value::Object(out))
}

/// An Anthropic error body (`{"type":"error","error":{"type","message"}}`) as OpenAI's shape, which the
/// Responses front door speaks. `None` when the body is not one.
#[must_use]
pub fn error_to_openai(body: &[u8]) -> Option<Value> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let error = value.get("error")?;
    let kind = error
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("api_error");
    Some(json!({"error": {
        "message": error.get("message").and_then(Value::as_str).unwrap_or("The provider failed the call."),
        "type": kind, "param": null, "code": kind}}))
}

#[derive(Default)]
struct Block {
    tool: Option<(String, String)>,
    arguments: String,
}

/// Reads a Messages event stream into [`Event`]s.
#[derive(Default)]
pub struct MessagesDecoder {
    id: Option<String>,
    model: Option<String>,
    tier: Option<String>,
    input: u64,
    cache_write: u64,
    cache_read: u64,
    output: u64,
    thinking_tokens: Option<u64>,
    saw_usage: bool,
    /// A count of the provider's could not be read, or its output was never counted.
    bad_usage: bool,
    saw_output: bool,
    stop: Option<String>,
    blocks: BTreeMap<u64, Block>,
    done: bool,
}

fn number(value: &Value, key: &str) -> Option<u64> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .filter(|n| *n <= 10_000_000)
}

impl MessagesDecoder {
    /// A decoder that has seen nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn absorb(&mut self, usage: &Value) {
        self.saw_usage = true;
        if crate::tokens::is_unreadable(
            usage,
            &[
                "input_tokens",
                "cache_creation_input_tokens",
                "cache_read_input_tokens",
                "output_tokens",
            ],
        ) {
            self.bad_usage = true;
        }
        if usage.get("output_tokens").is_some() {
            self.saw_output = true;
        }
        // Counts are cumulative: a later one replaces an earlier one, and one that is absent keeps it.
        self.input = number(usage, "input_tokens").unwrap_or(self.input);
        self.cache_write = number(usage, "cache_creation_input_tokens").unwrap_or(self.cache_write);
        self.cache_read = number(usage, "cache_read_input_tokens").unwrap_or(self.cache_read);
        self.output = number(usage, "output_tokens").unwrap_or(self.output);
        if let Some(thinking) = usage
            .get("output_tokens_details")
            .and_then(|d| number(d, "thinking_tokens"))
        {
            self.thinking_tokens = Some(thinking);
        }
    }

    fn usage(&self) -> Option<Usage> {
        if !self.saw_usage {
            return None;
        }
        // `input_tokens` counts only what follows the last cache breakpoint: the call's input is the sum.
        let input = self.input + self.cache_write + self.cache_read;
        Some(Usage {
            input_tokens: input,
            output_tokens: self.output,
            total_tokens: input + self.output,
            cached_tokens: self.cache_read,
            cache_write_tokens: self.cache_write,
            reasoning_tokens: self.thinking_tokens.map(|t| t.min(self.output)),
            unreadable: self.bad_usage || !self.saw_output,
        })
    }

    fn end(&mut self, events: &mut Vec<Event>) {
        self.done = true;
        let reason = self.stop.clone().unwrap_or_default();
        let (ending, finish) = match reason.as_str() {
            "end_turn" | "stop_sequence" => (Ending::Completed, "stop"),
            "tool_use" => (Ending::Completed, "tool_calls"),
            "max_tokens" | "model_context_window_exceeded" => (Ending::Length, "length"),
            "refusal" => (Ending::Incomplete, "content_filter"),
            _ => (Ending::Incomplete, "incomplete"),
        };
        events.push(Event::Done {
            ending,
            meta: ResponseMeta {
                usage: self.usage(),
                id: self.id.clone(),
                model: self.model.clone(),
                service_tier: self.tier.clone(),
                finish_reasons: vec![finish.to_owned()],
                billing_id: None,
            },
        });
    }
}

impl WireDecoder for MessagesDecoder {
    fn feed(&mut self, data: &[u8]) -> Vec<Event> {
        let mut events = Vec::new();
        if self.done {
            return events;
        }
        let Ok(event) = serde_json::from_slice::<Value>(data) else {
            return events;
        };
        let index = event.get("index").and_then(Value::as_u64).unwrap_or(0);
        match event.get("type").and_then(Value::as_str).unwrap_or("") {
            "message_start" => {
                let message = event.get("message").unwrap_or(&Value::Null);
                self.id = message
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| s.len() <= 256)
                    .map(str::to_owned);
                self.model = message
                    .get("model")
                    .and_then(Value::as_str)
                    .filter(|s| s.len() <= 256)
                    .map(str::to_owned);
                self.tier = message
                    .get("usage")
                    .and_then(|u| u.get("service_tier"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(usage) = message.get("usage").filter(|u| u.is_object()) {
                    self.absorb(usage);
                }
                events.push(Event::Created {
                    id: self.id.clone(),
                    created: None,
                    meta: ResponseMeta {
                        id: self.id.clone(),
                        model: self.model.clone(),
                        ..ResponseMeta::default()
                    },
                });
                events.extend(self.usage().map(|usage| Event::Progress { usage }));
            }
            "content_block_start" => {
                let block = event.get("content_block").unwrap_or(&Value::Null);
                match block.get("type").and_then(Value::as_str) {
                    Some("tool_use") => {
                        let field = |k: &str| {
                            block
                                .get(k)
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned()
                        };
                        self.blocks.insert(
                            index,
                            Block {
                                tool: Some((field("id"), field("name"))),
                                arguments: String::new(),
                            },
                        );
                    }
                    Some("text") => {
                        if let Some(text) = block
                            .get("text")
                            .and_then(Value::as_str)
                            .filter(|t| !t.is_empty())
                        {
                            events.push(Event::Text(text.to_owned()));
                        }
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let delta = event.get("delta").unwrap_or(&Value::Null);
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str) {
                            events.push(Event::Text(text.to_owned()));
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(text) = delta
                            .get("thinking")
                            .and_then(Value::as_str)
                            .filter(|t| !t.is_empty())
                        {
                            events.push(Event::Reasoning(text.to_owned()));
                        }
                    }
                    Some("input_json_delta") => {
                        if let (Some(block), Some(part)) = (
                            self.blocks.get_mut(&index),
                            delta.get("partial_json").and_then(Value::as_str),
                        ) {
                            block.arguments.push_str(part);
                            events.push(Event::Held {
                                bytes: part.len() as u64,
                            });
                        }
                    }
                    // `signature_delta` and the kinds not known yet: Anthropic says new ones may be added.
                    _ => {}
                }
            }
            "content_block_stop" => {
                if let Some(block) = self.blocks.remove(&index)
                    && let Some((call_id, name)) = block.tool
                {
                    events.push(Event::ToolCall {
                        call_id,
                        name,
                        arguments: if block.arguments.is_empty() {
                            "{}".to_owned()
                        } else {
                            block.arguments
                        },
                    });
                }
            }
            "message_delta" => {
                if let Some(reason) = event
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    self.stop = Some(reason.to_owned());
                }
                if let Some(usage) = event.get("usage").filter(|u| u.is_object()) {
                    self.absorb(usage);
                    events.extend(self.usage().map(|usage| Event::Progress { usage }));
                }
            }
            "message_stop" => self.end(&mut events),
            "error" => {
                self.done = true;
                events.push(Event::Failed {
                    meta: ResponseMeta::default(),
                });
            }
            // `ping`, and event types added later.
            _ => {}
        }
        events
    }

    fn finish(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        if !self.done && self.stop.is_some() {
            self.end(&mut events);
        }
        events
    }

    fn is_done(&self) -> bool {
        self.done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(blocks: &[Value]) -> Vec<Event> {
        let mut decoder = MessagesDecoder::new();
        let mut events: Vec<Event> = blocks
            .iter()
            .flat_map(|b| decoder.feed(b.to_string().as_bytes()))
            .collect();
        events.extend(decoder.finish());
        events
    }

    #[test]
    fn a_stream_with_thinking_text_and_a_tool_call_and_cached_input() {
        let events = decode(&[
            json!({"type": "message_start", "message": {"id": "msg_1", "model": "claude-x", "usage": {"input_tokens": 25, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 10, "output_tokens": 1}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "hm"}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "ping"}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "ok"}}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "get", "input": {}}}),
            json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "{\"a\":"}}),
            json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "1}"}}),
            json!({"type": "content_block_stop", "index": 2}),
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use", "stop_sequence": null}, "usage": {"output_tokens": 15}}),
            json!({"type": "message_stop"}),
        ]);
        assert!(matches!(&events[0], Event::Created { id: Some(id), .. } if id == "msg_1"));
        assert!(events.contains(&Event::Reasoning("hm".into())));
        assert!(events.contains(&Event::Text("ok".into())));
        assert!(events.contains(&Event::ToolCall {
            call_id: "toolu_1".into(),
            name: "get".into(),
            arguments: "{\"a\":1}".into()
        }));
        let Some(Event::Done { ending, meta }) = events.last() else {
            panic!("{events:?}")
        };
        assert_eq!(*ending, Ending::Completed);
        let usage = meta.usage.expect("usage");
        // Input is the sum of the three input fields; output is the cumulative count of the last message_delta.
        assert_eq!(
            (
                usage.input_tokens,
                usage.cached_tokens,
                usage.output_tokens,
                usage.total_tokens
            ),
            (135, 100, 15, 150)
        );
        assert_eq!(
            usage.reasoning_tokens, None,
            "thinking tokens are inside output_tokens, not reported apart"
        );
        assert_eq!(meta.finish_reasons, ["tool_calls"]);
    }

    #[test]
    fn max_tokens_is_length_an_in_stream_error_fails_and_a_cut_stream_is_no_answer() {
        let length = decode(&[
            json!({"type": "message_start", "message": {"id": "m", "usage": {"input_tokens": 1}}}),
            json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"}, "usage": {"output_tokens": 4}}),
            json!({"type": "message_stop"}),
        ]);
        assert!(matches!(
            length.last(),
            Some(Event::Done {
                ending: Ending::Length,
                ..
            })
        ));
        let failed = decode(&[
            json!({"type": "message_start", "message": {"id": "m"}}),
            json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
        ]);
        assert!(matches!(failed.last(), Some(Event::Failed { .. })));
        let cut = decode(&[
            json!({"type": "message_start", "message": {"id": "m"}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "a"}}),
        ]);
        assert!(cut.iter().all(|e| !e.is_terminal()));
    }

    #[test]
    fn the_counts_so_far_are_progress_and_the_last_one_is_cumulative() {
        let events = decode(&[
            json!({"type": "message_start", "message": {"id": "m", "usage": {"input_tokens": 25, "cache_read_input_tokens": 100, "output_tokens": 1}}}),
            json!({"type": "message_delta", "delta": {}, "usage": {"output_tokens": 15}}),
        ]);
        let progress: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::Progress { usage } => Some((usage.input_tokens, usage.output_tokens)),
                _ => None,
            })
            .collect();
        assert_eq!(progress, [(125, 1), (125, 15)]);
    }

    #[test]
    fn a_responses_request_becomes_a_messages_request() {
        let body = json!({"model": "claude-x", "instructions": "be brief", "reasoning": {"effort": "minimal"},
            "input": [
                {"role": "developer", "content": "more rules"},
                {"role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"type": "function_call", "call_id": "c1", "name": "f", "arguments": "{\"x\":1}"},
                {"type": "function_call", "call_id": "c2", "name": "g", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c1", "output": "42"},
                {"type": "function_call_output", "call_id": "c2", "output": "7"}],
            "tools": [{"type": "function", "name": "f", "description": "d", "parameters": {"type": "object", "properties": {}}}],
            "tool_choice": "required"});
        let settings = AnthropicSettings {
            thinking: Thinking::Adaptive,
            ..AnthropicSettings::default()
        };
        let request = to_messages_request(body.as_object().unwrap(), &settings).unwrap();
        assert_eq!(request["system"], "be brief\n\nmore rules");
        assert_eq!(
            request["max_tokens"], 8192,
            "required by the API, so a default"
        );
        assert_eq!(
            request["messages"][0],
            json!({"role": "user", "content": [{"type": "text", "text": "hi"}]})
        );
        // Two calls are one assistant turn; the two results are one user turn.
        assert_eq!(
            request["messages"][1]["content"].as_array().unwrap().len(),
            2
        );
        assert_eq!(
            request["messages"][1]["content"][0]["input"],
            json!({"x": 1})
        );
        assert_eq!(
            request["messages"][2]["content"][1],
            json!({"type": "tool_result", "tool_use_id": "c2", "content": "7"})
        );
        assert_eq!(
            request["tools"][0]["input_schema"],
            json!({"type": "object", "properties": {}})
        );
        assert_eq!(request["tool_choice"], json!({"type": "any"}));
        assert_eq!(request["output_config"], json!({"effort": "low"}));
        assert_eq!(
            request["thinking"],
            json!({"type": "adaptive", "display": "summarized"})
        );
        assert!(request.get("input").is_none());
        let plain =
            to_messages_request(body.as_object().unwrap(), &AnthropicSettings::default()).unwrap();
        assert!(plain.get("thinking").is_none());
    }

    #[test]
    fn what_messages_cannot_carry_is_refused_by_name_and_an_error_body_is_reshaped() {
        for body in [
            json!({"model": "m", "input": "x", "previous_response_id": "r"}),
            json!({"model": "m", "input": "x", "tools": [{"type": "web_search"}]}),
            json!({"model": "m", "input": "x", "text": {"format": {"type": "json_object"}}}),
            json!({"model": "m", "input": [{"type": "function_call", "call_id": "c", "name": "f", "arguments": "not json"}]}),
        ] {
            assert!(
                to_messages_request(body.as_object().unwrap(), &AnthropicSettings::default())
                    .is_err(),
                "{body}"
            );
        }
        let error = error_to_openai(br#"{"type":"error","error":{"type":"rate_limit_error","message":"slow"},"request_id":"r"}"#).unwrap();
        assert_eq!(error["error"]["code"], "rate_limit_error");
        assert_eq!(error["error"]["message"], "slow");
    }
}

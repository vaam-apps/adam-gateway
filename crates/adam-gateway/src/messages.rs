//! The Anthropic Messages front door (ADR-0058, amended 2026-12-03): `POST /anthropic/v1/messages` and the model
//! list under `/anthropic/v1/models`, for callers that speak Anthropic's wire (its SDKs, tools built on them).
//!
//! It adds a translation at the edge of the gateway and no other path (ADR-0058, "One internal answer stream"): the
//! Messages request becomes a Responses request, the gateway's one internal request, and goes through the same steps
//! as `/v1/responses` (caller, model, effort, provider, balance, usage record, metrics: [`crate::api::forward`]). The
//! provider's events ([`Event`]) come back as Anthropic's stream events, or folded into one `Message` for a caller
//! that did not stream. Any provider serves it, whatever its own wire.
//!
//! Anthropic's facts were read on 2026-12-03 (*verified* unless marked):
//! - the request and its content blocks: <https://platform.claude.com/docs/en/api/messages>;
//! - the event flow, "1. `message_start` ... 2. A series of content blocks ... 3. One or more `message_delta`
//!   events ... 4. A final `message_stop` event", any number of `ping` events, and the `error` event:
//!   <https://platform.claude.com/docs/en/build-with-claude/streaming>;
//! - the error body and the status table: <https://platform.claude.com/docs/en/api/errors> (see `error.rs`);
//! - the `Message` fields, the stop reasons (`end_turn`, `max_tokens`, `stop_sequence`, `tool_use`, `pause_turn`,
//!   `refusal`, `model_context_window_exceeded`) and the usage fields: the Python SDK's `types/message.py`,
//!   `stop_reason.py`, `usage.py` and `message_delta_usage.py` at `main`
//!   (<https://github.com/anthropics/anthropic-sdk-python/tree/main/src/anthropic/types>);
//! - the model list: <https://platform.claude.com/docs/en/api/models/list>.

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json};
use bytes::Bytes;
use futures_util::{Stream, StreamExt as _};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::time::{Instant, sleep_until};

use crate::api::{Answer, Gateway, Tapped, forward};
use crate::catalogue::ModelEntry;
use crate::error::{GatewayError, anthropic_body};
use crate::event::{Ending, Event};
use crate::provider::ProviderError;
use crate::signed_agents::SignedCall;
use crate::telemetry::Outcome;
use crate::tokens::{ResponseMeta, Usage};
use crate::wire::Wire;

/// The usage event's `operation` for a call through this front door.
pub const OPERATION: &str = "messages";

/// The most stop sequences a call may name. The gateway's own bound: Anthropic's pages name none (*unverified*).
const MAX_STOP_SEQUENCES: usize = 16;
/// The longest stop sequence, in bytes. The gateway's own bound.
const MAX_STOP_LEN: usize = 256;

/// The routes, nested under the surface's prefix (`surfaces.anthropic.basePath`, default `/anthropic/v1`) by
/// [`crate::api::router_under`]. The model list is public like the OpenAI surface's; the call needs the edge's identity.
pub fn router() -> Router<Arc<Gateway>> {
    Router::new()
        .route("/messages", post(messages))
        .route("/models", get(list_models))
        .route("/models/{id}", get(get_model))
}

/// A request the gateway cannot carry. Names no value.
pub type Refused = &'static str;

/// What the caller asked of the answer's form. The provider never sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ask {
    /// `stream: true`: Anthropic's events, else one `Message`.
    pub stream: bool,
    /// Thinking was asked for and is to be shown: reasoning text becomes `thinking` blocks. Without it, reasoning
    /// text is dropped, as Anthropic returns no thinking block unasked.
    pub thinking: bool,
    /// `stop_sequences`, applied by the gateway to the answer's text.
    pub stop_sequences: Vec<String>,
}

fn text_of(block: &Value) -> &str {
    block.get("text").and_then(Value::as_str).unwrap_or("")
}

fn image(block: &Value) -> Result<Value, Refused> {
    let source = block
        .get("source")
        .ok_or("an image block without a source")?;
    let url = match source.get("type").and_then(Value::as_str) {
        Some("base64") => {
            let media = source
                .get("media_type")
                .and_then(Value::as_str)
                .ok_or("a base64 image without a media_type")?;
            let data = source
                .get("data")
                .and_then(Value::as_str)
                .ok_or("a base64 image without data")?;
            format!("data:{media};base64,{data}")
        }
        Some("url") => source
            .get("url")
            .and_then(Value::as_str)
            .ok_or("a URL image without a url")?
            .to_owned(),
        _ => return Err("an image whose source is neither base64 nor a URL"),
    };
    Ok(json!({"type": "input_image", "image_url": url}))
}

/// A `tool_result`'s content as the text of a `function_call_output`.
fn tool_output(content: Option<&Value>) -> Result<String, Refused> {
    match content {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(text)) => Ok(text.clone()),
        Some(Value::Array(blocks)) => {
            let mut texts = Vec::new();
            for block in blocks {
                if block.get("type").and_then(Value::as_str) != Some("text") {
                    return Err("a tool_result with content other than text");
                }
                texts.push(text_of(block));
            }
            Ok(texts.join("\n"))
        }
        Some(_) => Err("a tool_result whose content is neither text nor a list of blocks"),
    }
}

fn flush(role: &str, parts: &mut Vec<Value>, input: &mut Vec<Value>) {
    if !parts.is_empty() {
        input.push(json!({"type": "message", "role": role, "content": std::mem::take(parts)}));
    }
}

/// One Messages turn as Responses input items, in order: a message for the text and images, a `function_call` for each
/// `tool_use`, a `function_call_output` for each `tool_result`.
fn turn(role: &str, content: &Value, input: &mut Vec<Value>) -> Result<(), Refused> {
    let text_type = if role == "user" {
        "input_text"
    } else {
        "output_text"
    };
    let mut parts = Vec::new();
    match content {
        Value::String(text) => parts.push(json!({"type": text_type, "text": text})),
        Value::Array(blocks) => {
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => parts.push(json!({"type": text_type, "text": text_of(block)})),
                    Some("image") if role == "user" => parts.push(image(block)?),
                    Some("tool_use") if role == "assistant" => {
                        flush(role, &mut parts, input);
                        let id = block
                            .get("id")
                            .and_then(Value::as_str)
                            .ok_or("a tool_use without an id")?;
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .ok_or("a tool_use without a name")?;
                        let arguments = block
                            .get("input")
                            .filter(|i| i.is_object())
                            .map_or_else(|| "{}".to_owned(), Value::to_string);
                        input.push(json!({"type": "function_call", "call_id": id, "name": name, "arguments": arguments}));
                    }
                    Some("tool_result") if role == "user" => {
                        flush(role, &mut parts, input);
                        let id = block
                            .get("tool_use_id")
                            .and_then(Value::as_str)
                            .ok_or("a tool_result without a tool_use_id")?;
                        let output = tool_output(block.get("content"))?;
                        input.push(
                            json!({"type": "function_call_output", "call_id": id, "output": output}),
                        );
                    }
                    // A thinking block cannot be checked anywhere but at Anthropic, and the gateway's own carry no
                    // signature: it is dropped, as the Anthropic adapter drops a Responses `reasoning` item.
                    Some("thinking" | "redacted_thinking") => {}
                    _ => {
                        return Err(
                            "a content block the gateway does not carry (it carries text, image, tool_use and tool_result)",
                        );
                    }
                }
            }
        }
        _ => return Err("a message with no content"),
    }
    flush(role, &mut parts, input);
    Ok(())
}

/// A Messages request as a Responses request, and what the caller asked of the answer's form.
///
/// # Errors
/// [`Refused`] for a request that is not a Messages request, or that asks for what the gateway does not carry:
/// server tools, server-held state (`container`, `mcp_servers`, `context_management`), structured output, a
/// document block, an image inside a tool result.
pub fn to_responses_request(body: &Value) -> Result<(Value, Ask), Refused> {
    let body = body.as_object().ok_or("the body is not a JSON object")?;
    for key in ["container", "mcp_servers", "context_management"] {
        if body.get(key).is_some_and(|v| !v.is_null()) {
            return Err(
                "server-held features (`container`, `mcp_servers`, `context_management`) are not served",
            );
        }
    }
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .ok_or("`model` is missing")?;
    let max_tokens = body
        .get("max_tokens")
        .and_then(Value::as_u64)
        .ok_or("`max_tokens` is missing or not a whole number")?;
    if max_tokens == 0 {
        return Err("`max_tokens` is 0 (filling the prompt cache without an answer is not served)");
    }

    let mut instructions: Vec<String> = Vec::new();
    match body.get("system") {
        None | Some(Value::Null) => {}
        Some(Value::String(text)) => instructions.push(text.clone()),
        Some(Value::Array(blocks)) => {
            for block in blocks {
                if block.get("type").and_then(Value::as_str) != Some("text") {
                    return Err("a system block that is not text");
                }
                instructions.push(text_of(block).to_owned());
            }
        }
        Some(_) => return Err("`system` is neither a string nor a list of text blocks"),
    }

    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .ok_or("`messages` is missing")?;
    let mut input = Vec::new();
    for message in messages {
        let content = message.get("content").ok_or("a message with no content")?;
        match message.get("role").and_then(Value::as_str) {
            Some(role @ ("user" | "assistant")) => turn(role, content, &mut input)?,
            // The reference lists a `system` role in `messages`: its text joins the instructions.
            Some("system") => {
                let mut items = Vec::new();
                turn("user", content, &mut items)?;
                for item in items {
                    for part in item["content"].as_array().into_iter().flatten() {
                        if part["type"] != "input_text" {
                            return Err("a system message with content other than text");
                        }
                        instructions.push(text_of(part).to_owned());
                    }
                }
            }
            _ => return Err("a message with no usable role"),
        }
    }

    let mut out = Map::new();
    out.insert("model".into(), json!(model));
    out.insert("input".into(), Value::Array(input));
    out.insert("max_output_tokens".into(), json!(max_tokens));
    out.insert("stream".into(), json!(true));
    // A Messages caller holds its own conversation: nothing is kept upstream.
    out.insert("store".into(), json!(false));
    if !instructions.is_empty() {
        out.insert("instructions".into(), json!(instructions.join("\n\n")));
    }
    for key in ["temperature", "top_p"] {
        if let Some(value) = body.get(key).filter(|v| !v.is_null()) {
            if !value.is_number() {
                return Err("`temperature` or `top_p` is not a number");
            }
            out.insert(key.into(), value.clone());
        }
    }

    let mut reasoning = Map::new();
    let mut thinking = false;
    if let Some(config) = body.get("thinking").filter(|t| !t.is_null()) {
        match config.get("type").and_then(Value::as_str) {
            Some("enabled" | "adaptive") => {
                // Ask for the reasoning's text. A provider that returns none returns no thinking block.
                reasoning.insert("summary".into(), json!("auto"));
                thinking = config.get("display").and_then(Value::as_str) != Some("omitted");
            }
            Some("disabled" | "between_tools") => {}
            _ => return Err("a `thinking` type the gateway does not know"),
        }
    }
    if let Some(config) = body.get("output_config").filter(|c| !c.is_null()) {
        if config.get("format").is_some_and(|f| !f.is_null()) {
            return Err("structured output (`output_config.format`)");
        }
        if let Some(effort) = config.get("effort").filter(|e| !e.is_null()) {
            // Messages' efforts (low, medium, high, xhigh, max) are all Responses efforts: the catalogue checks it.
            let effort = effort
                .as_str()
                .ok_or("`output_config.effort` is not a string")?;
            reasoning.insert("effort".into(), json!(effort));
        }
    }
    if !reasoning.is_empty() {
        out.insert("reasoning".into(), Value::Object(reasoning));
    }

    if let Some(tools) = body.get("tools").filter(|t| !t.is_null()) {
        let mut converted = Vec::new();
        for tool in tools.as_array().ok_or("`tools` is not a list")? {
            match tool.get("type").and_then(Value::as_str) {
                None | Some("custom") => {}
                Some(_) => {
                    return Err(
                        "a server tool (only custom tools with an input_schema are carried)",
                    );
                }
            }
            let name = tool
                .get("name")
                .and_then(Value::as_str)
                .ok_or("a tool without a name")?;
            let mut function = json!({
                "type": "function",
                "name": name,
                "parameters": tool.get("input_schema").cloned().unwrap_or_else(|| json!({"type": "object"})),
                // Responses' `strict` defaults to true (*unverified* for every provider); Messages' is off unless asked.
                "strict": tool.get("strict").and_then(Value::as_bool).unwrap_or(false),
            });
            if let Some(description) = tool.get("description").and_then(Value::as_str) {
                function["description"] = json!(description);
            }
            converted.push(function);
        }
        if !converted.is_empty() {
            out.insert("tools".into(), Value::Array(converted));
        }
    }
    if let Some(choice) = body.get("tool_choice").filter(|c| !c.is_null()) {
        let mapped = match choice.get("type").and_then(Value::as_str) {
            Some("auto") => json!("auto"),
            Some("any") => json!("required"),
            Some("none") => json!("none"),
            Some("tool") => {
                let name = choice
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or("a tool_choice of type tool without a name")?;
                json!({"type": "function", "name": name})
            }
            _ => return Err("a tool_choice the gateway does not know"),
        };
        out.insert("tool_choice".into(), mapped);
        if choice
            .get("disable_parallel_tool_use")
            .and_then(Value::as_bool)
            == Some(true)
        {
            out.insert("parallel_tool_calls".into(), json!(false));
        }
    }

    let mut stop_sequences = Vec::new();
    if let Some(stops) = body.get("stop_sequences").filter(|s| !s.is_null()) {
        let stops = stops
            .as_array()
            .ok_or("`stop_sequences` is not a list of strings")?;
        if stops.len() > MAX_STOP_SEQUENCES {
            return Err("more than 16 stop sequences");
        }
        for stop in stops {
            let stop = stop
                .as_str()
                .ok_or("`stop_sequences` is not a list of strings")?;
            if stop.is_empty() || stop.len() > MAX_STOP_LEN {
                return Err("a stop sequence that is empty or longer than 256 bytes");
            }
            stop_sequences.push(stop.to_owned());
        }
    }

    let ask = Ask {
        stream: body.get("stream").and_then(Value::as_bool) == Some(true),
        thinking,
        stop_sequences,
    };
    Ok((Value::Object(out), ask))
}

/// Applies stop sequences to text that arrives in pieces. It holds back the end of the text that could still be the
/// start of a stop sequence, so a sequence split across two pieces is found too.
#[derive(Debug, Default)]
pub struct StopScanner {
    stops: Vec<String>,
    keep: usize,
    held: String,
}

impl StopScanner {
    /// A scanner for these sequences. With none, text passes at once.
    #[must_use]
    pub fn new(stops: Vec<String>) -> Self {
        let keep = stops.iter().map(String::len).max().unwrap_or(1) - 1;
        Self {
            stops,
            keep,
            held: String::new(),
        }
    }

    /// A piece of text: what can be sent now, and the stop sequence it reached, if any. After a match, the text from
    /// the sequence on is dropped.
    pub fn push(&mut self, piece: &str) -> (String, Option<String>) {
        self.held.push_str(piece);
        let found = self
            .stops
            .iter()
            .filter_map(|stop| self.held.find(stop.as_str()).map(|at| (at, stop)))
            .min_by_key(|(at, _)| *at);
        if let Some((at, stop)) = found {
            let stop = stop.clone();
            let mut sent = std::mem::take(&mut self.held);
            sent.truncate(at);
            return (sent, Some(stop));
        }
        let mut cut = self.held.len().saturating_sub(self.keep);
        while !self.held.is_char_boundary(cut) {
            cut -= 1;
        }
        (self.held.drain(..cut).collect(), None)
    }

    /// The text block ended: what was held back goes.
    pub fn flush(&mut self) -> String {
        std::mem::take(&mut self.held)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Open {
    Text,
    Thinking,
}

/// Turns the gateway's events into Anthropic's stream events, in the documented order: `message_start`, then each
/// content block as `content_block_start`, its deltas and `content_block_stop`, then `message_delta` with the stop
/// reason and the usage, then `message_stop`; or an `error` event, after which nothing follows.
pub struct Assembler {
    id: String,
    model: String,
    thinking: bool,
    stops: StopScanner,
    open: Option<(Open, u64)>,
    next: u64,
    tool_used: bool,
    stopped: Option<String>,
    ended: bool,
}

/// Anthropic's `usage` from the gateway's counts. Anthropic's `input_tokens` leaves out the cache reads and writes
/// (ADR-0058, the Anthropic adapter sums the three), so the gateway's input count is split back.
#[must_use]
pub fn usage_json(usage: Option<Usage>) -> Value {
    let usage = usage.unwrap_or_default();
    let plain = usage
        .input_tokens
        .saturating_sub(usage.cached_tokens)
        .saturating_sub(usage.cache_write_tokens);
    let mut value = json!({
        "input_tokens": plain,
        "cache_creation_input_tokens": usage.cache_write_tokens,
        "cache_read_input_tokens": usage.cached_tokens,
        "output_tokens": usage.output_tokens,
    });
    if let Some(thinking) = usage.reasoning_tokens {
        value["output_tokens_details"] = json!({"thinking_tokens": thinking});
    }
    value
}

impl Assembler {
    /// An answer to a caller that asked `ask`, named `model` (the catalogue id).
    #[must_use]
    pub fn new(ask: &Ask, model: String) -> Self {
        Self {
            id: format!("msg_{}", uuid::Uuid::new_v4().simple()),
            model,
            thinking: ask.thinking,
            stops: StopScanner::new(ask.stop_sequences.clone()),
            open: None,
            next: 0,
            tool_used: false,
            stopped: None,
            ended: false,
        }
    }

    /// Whether the answer is over (a `message_stop` or an `error` went out).
    #[must_use]
    pub fn is_ended(&self) -> bool {
        self.ended
    }

    /// The first events: `message_start` (the counts come with `message_delta`, as the provider gives them at the end)
    /// and a `ping`.
    pub fn start(&self, out: &mut Vec<Value>) {
        out.push(json!({"type": "message_start", "message": {
            "id": self.id, "type": "message", "role": "assistant", "content": [], "model": self.model,
            "stop_reason": null, "stop_sequence": null, "usage": {"input_tokens": 0, "output_tokens": 0}}}));
        out.push(json!({"type": "ping"}));
    }

    fn close(&mut self, out: &mut Vec<Value>) {
        if let Some((_, index)) = self.open.take() {
            out.push(json!({"type": "content_block_stop", "index": index}));
        }
    }

    fn open_block(&mut self, kind: Open, out: &mut Vec<Value>) -> u64 {
        if let Some((open, index)) = self.open
            && open == kind
        {
            return index;
        }
        if kind == Open::Text {
            self.close(out);
        } else {
            self.settle(out);
        }
        let index = self.next;
        self.next += 1;
        let block = match kind {
            Open::Text => json!({"type": "text", "text": ""}),
            Open::Thinking => json!({"type": "thinking", "thinking": "", "signature": ""}),
        };
        out.push(json!({"type": "content_block_start", "index": index, "content_block": block}));
        self.open = Some((kind, index));
        index
    }

    /// The text held back for the stop sequences goes, then the open block closes.
    fn settle(&mut self, out: &mut Vec<Value>) {
        let rest = self.stops.flush();
        if !rest.is_empty() {
            let index = self.open_block(Open::Text, out);
            out.push(json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": rest}}));
        }
        self.close(out);
    }

    /// End the answer with an `error` event.
    pub fn fail(&mut self, kind: &'static str, message: &'static str, out: &mut Vec<Value>) {
        if self.ended {
            return;
        }
        self.ended = true;
        out.push(json!({"type": "error", "error": {"type": kind, "message": message}}));
    }

    /// The provider's stream failed.
    pub fn fail_provider(&mut self, error: ProviderError, out: &mut Vec<Value>) {
        if error == ProviderError::Timeout {
            self.fail("timeout_error", "The provider stopped answering.", out);
        } else {
            self.fail("api_error", "The provider closed the answer early.", out);
        }
    }

    /// One of the provider's events.
    pub fn on_event(&mut self, event: Event, out: &mut Vec<Value>) {
        if self.ended {
            return;
        }
        match event {
            Event::Text(piece) => {
                if self.stopped.is_some() {
                    return;
                }
                let (sent, reached) = self.stops.push(&piece);
                if !sent.is_empty() {
                    let index = self.open_block(Open::Text, out);
                    out.push(json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": sent}}));
                }
                if let Some(stop) = reached {
                    self.close(out);
                    self.stopped = Some(stop);
                }
            }
            Event::Reasoning(piece) => {
                if !self.thinking || self.stopped.is_some() || piece.is_empty() {
                    return;
                }
                let index = self.open_block(Open::Thinking, out);
                out.push(json!({"type": "content_block_delta", "index": index, "delta": {"type": "thinking_delta", "thinking": piece}}));
            }
            Event::ToolCall {
                call_id,
                name,
                arguments,
            } => {
                if self.stopped.is_some() {
                    return;
                }
                self.settle(out);
                let index = self.next;
                self.next += 1;
                self.tool_used = true;
                out.push(json!({"type": "content_block_start", "index": index,
                    "content_block": {"type": "tool_use", "id": call_id, "name": name, "input": {}}}));
                // The gateway's events carry a tool call whole: its input goes as one piece.
                out.push(json!({"type": "content_block_delta", "index": index,
                    "delta": {"type": "input_json_delta", "partial_json": arguments}}));
                out.push(json!({"type": "content_block_stop", "index": index}));
            }
            Event::Done { ending, meta } => {
                if self.stopped.is_none() {
                    self.settle(out);
                }
                self.close(out);
                let reason = self.stop_reason(ending, &meta);
                let mut usage = usage_json(meta.usage);
                crate::billing_id::insert(&mut usage, meta.billing_id.as_deref());
                out.push(json!({"type": "message_delta",
                    "delta": {"stop_reason": reason, "stop_sequence": self.stopped},
                    "usage": usage}));
                out.push(json!({"type": "message_stop"}));
                self.ended = true;
            }
            Event::Failed { .. } => self.fail("api_error", "The provider failed the call.", out),
            Event::Malformed => self.fail(
                "api_error",
                "The gateway could not read the provider's answer.",
                out,
            ),
            Event::Created { .. } | Event::Progress { .. } | Event::Held { .. } | Event::Other => {}
        }
    }

    fn stop_reason(&self, ending: Ending, meta: &ResponseMeta) -> &'static str {
        if self.stopped.is_some() {
            return "stop_sequence";
        }
        match ending {
            Ending::Completed if self.tool_used => "tool_use",
            Ending::Completed => "end_turn",
            Ending::Length => "max_tokens",
            Ending::Incomplete if meta.finish_reasons.iter().any(|r| r == "content_filter") => {
                "refusal"
            }
            Ending::Incomplete => "end_turn",
        }
    }
}

/// The text of a Responses `reasoning` item: its `content` parts (`reasoning_text`), else its `summary` parts, one per line.
fn reasoning_text(item: &Value) -> String {
    let parts = |key: &str| -> Vec<&str> {
        item.get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(text_of)
            .filter(|text| !text.is_empty())
            .collect()
    };
    let content = parts("content");
    if content.is_empty() {
        parts("summary")
    } else {
        content
    }
    .join("\n")
}

/// A whole Responses object (a provider that answered in JSON though asked to stream) as the gateway's events.
#[must_use]
pub fn events_of_response(body: &[u8]) -> Vec<Event> {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return vec![Event::Malformed];
    };
    let meta = ResponseMeta::from_body(body);
    let mut events = Vec::new();
    let mut reasoned = false;
    for item in value
        .get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        match item.get("type").and_then(Value::as_str) {
            Some("message") => {
                for part in item
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if part.get("type").and_then(Value::as_str) == Some("output_text") {
                        events.push(Event::Text(text_of(part).to_owned()));
                    }
                }
            }
            Some("reasoning") => {
                let text = reasoning_text(item);
                if !text.is_empty() {
                    // Several reasoning items are one reasoning, one line each.
                    if reasoned {
                        events.push(Event::Reasoning("\n".to_owned()));
                    }
                    events.push(Event::Reasoning(text));
                    reasoned = true;
                }
            }
            Some("function_call") => {
                let field = |k: &str| item.get(k).and_then(Value::as_str).map(str::to_owned);
                events.push(
                    match (field("call_id"), field("name"), field("arguments")) {
                        (Some(call_id), Some(name), Some(arguments)) => Event::ToolCall {
                            call_id,
                            name,
                            arguments,
                        },
                        _ => Event::Malformed,
                    },
                );
            }
            _ => {}
        }
    }
    let status = value.get("status").and_then(Value::as_str);
    let reason = value
        .get("incomplete_details")
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str);
    events.push(match status {
        Some("failed") => Event::Failed { meta },
        Some("incomplete") if reason == Some("max_output_tokens") => Event::Done {
            ending: Ending::Length,
            meta,
        },
        Some("incomplete") => Event::Done {
            ending: Ending::Incomplete,
            meta,
        },
        _ => Event::Done {
            ending: Ending::Completed,
            meta,
        },
    });
    events
}

/// Anthropic's stream events folded into one `Message`, as an SDK accumulates them. An `error` event is the error.
///
/// # Errors
/// The `error` object of an `error` event.
pub fn accumulate(events: &[Value]) -> Result<Value, Value> {
    let mut message = Value::Null;
    let mut inputs: BTreeMap<u64, String> = BTreeMap::new();
    for event in events {
        let index = event.get("index").and_then(Value::as_u64);
        match event.get("type").and_then(Value::as_str) {
            Some("message_start") => message = event["message"].clone(),
            Some("content_block_start") => {
                if let Some(content) = message["content"].as_array_mut() {
                    content.push(event["content_block"].clone());
                }
            }
            Some("content_block_delta") => {
                let Some(index) = index else { continue };
                let delta = &event["delta"];
                let Some(block) = message["content"]
                    .as_array_mut()
                    .and_then(|c| c.get_mut(usize::try_from(index).unwrap_or(usize::MAX)))
                else {
                    continue;
                };
                let append = |block: &mut Value, key: &str, piece: &Value| {
                    let mut text = block[key].as_str().unwrap_or("").to_owned();
                    text.push_str(piece.as_str().unwrap_or(""));
                    block[key] = json!(text);
                };
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => append(block, "text", &delta["text"]),
                    Some("thinking_delta") => append(block, "thinking", &delta["thinking"]),
                    Some("signature_delta") => block["signature"] = delta["signature"].clone(),
                    Some("input_json_delta") => inputs
                        .entry(index)
                        .or_default()
                        .push_str(delta["partial_json"].as_str().unwrap_or("")),
                    _ => {}
                }
            }
            Some("content_block_stop") => {
                let Some(index) = index else { continue };
                if let Some(json) = inputs.remove(&index)
                    && let Some(block) = message["content"]
                        .as_array_mut()
                        .and_then(|c| c.get_mut(usize::try_from(index).unwrap_or(usize::MAX)))
                {
                    // A tool's input is always an object; arguments that are not one become an empty object.
                    block["input"] = serde_json::from_str::<Value>(&json)
                        .ok()
                        .filter(Value::is_object)
                        .unwrap_or_else(|| json!({}));
                }
            }
            Some("message_delta") => {
                message["stop_reason"] = event["delta"]["stop_reason"].clone();
                message["stop_sequence"] = event["delta"]["stop_sequence"].clone();
                message["usage"] = event["usage"].clone();
            }
            Some("error") => return Err(event["error"].clone()),
            _ => {}
        }
    }
    Ok(message)
}

fn sse(events: &[Value]) -> Bytes {
    let mut out = String::new();
    for event in events {
        let name = event.get("type").and_then(Value::as_str).unwrap_or("error");
        out.push_str("event: ");
        out.push_str(name);
        out.push_str("\ndata: ");
        out.push_str(&event.to_string());
        out.push_str("\n\n");
    }
    Bytes::from(out)
}

/// The answer's stream as Anthropic's SSE. A `ping` goes after 15 s of silence, as the compact stream's keep-alive.
/// The provider's stream is read to its end even after `message_stop` or a stop sequence, so the call is metered from
/// the provider's own count.
fn stream_body(
    chunks: Box<Tapped>,
    mut assembler: Assembler,
) -> impl Stream<Item = Result<Bytes, io::Error>> + Send {
    let mut chunks = chunks;
    async_stream::stream! {
        let mut out = Vec::new();
        assembler.start(&mut out);
        yield Ok(sse(&out));
        let mut last_write = Instant::now();
        loop {
            let keep_alive = last_write + adam_llm_stream::KEEP_ALIVE_AFTER;
            let mut out = Vec::new();
            let mut ended = false;
            tokio::select! {
                next = chunks.next() => match next {
                    Some(Ok(chunk)) => {
                        for event in chunk.events {
                            assembler.on_event(event, &mut out);
                        }
                    }
                    Some(Err(error)) => assembler.fail_provider(error, &mut out),
                    None => {
                        // A stream that ends with neither `message_stop` nor an error was cut.
                        assembler.fail("api_error", "The provider closed the answer early.", &mut out);
                        ended = true;
                    }
                },
                () = sleep_until(keep_alive), if !assembler.is_ended() => {
                    out.push(json!({"type": "ping"}));
                }
            }
            if !out.is_empty() {
                last_write = Instant::now();
                yield Ok(sse(&out));
            }
            if ended {
                break;
            }
        }
    }
}

/// The status of an answer that failed after the provider accepted it, for a caller that did not stream.
fn failure_status(error: &Value) -> StatusCode {
    match error.get("type").and_then(Value::as_str) {
        Some("timeout_error") => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::BAD_GATEWAY,
    }
}

fn json_response(status: StatusCode, body: &Value) -> Response {
    (status, Json(body)).into_response()
}

/// A provider's own error (OpenAI's shape, as the adapters render it) in Anthropic's shape, with its status kept.
fn provider_error(status: StatusCode, body: &[u8]) -> Response {
    let message = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| {
            v.get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .map(|m| m.chars().take(1024).collect::<String>())
        })
        .unwrap_or_else(|| "The provider failed the call.".to_owned());
    json_response(status, &anthropic_body(status, &message, None))
}

async fn render(answer: Answer, entry: &ModelEntry, ask: &Ask) -> Response {
    let assembler = Assembler::new(ask, entry.id.clone());
    match answer {
        Answer::Full { status, body, .. } if !status.is_success() => provider_error(status, &body),
        Answer::Full {
            body, billing_id, ..
        } => {
            let mut assembler = assembler;
            let mut out = Vec::new();
            assembler.start(&mut out);
            let mut events = events_of_response(&body);
            if let Some(id) = &billing_id {
                crate::billing_id::tag(&mut events, id);
            }
            for event in events {
                assembler.on_event(event, &mut out);
            }
            if !assembler.is_ended() {
                assembler.fail(
                    "api_error",
                    "The provider closed the answer early.",
                    &mut out,
                );
            }
            if ask.stream {
                sse_response(Body::from(sse(&out)))
            } else {
                whole(&out)
            }
        }
        Answer::Stream { status, chunks, .. } if !status.is_success() => {
            drop(chunks);
            provider_error(status, b"")
        }
        Answer::Stream { chunks, .. } if ask.stream => {
            sse_response(Body::from_stream(stream_body(chunks, assembler)))
        }
        Answer::Stream { chunks, .. } => collect(chunks, assembler).await,
    }
}

fn whole(events: &[Value]) -> Response {
    match accumulate(events) {
        Ok(message) => json_response(StatusCode::OK, &message),
        Err(error) => {
            let status = failure_status(&error);
            json_response(status, &json!({"type": "error", "error": error}))
        }
    }
}

async fn collect(chunks: Box<Tapped>, mut assembler: Assembler) -> Response {
    let mut chunks = chunks;
    let mut out = Vec::new();
    assembler.start(&mut out);
    while let Some(next) = chunks.next().await {
        match next {
            Ok(chunk) => {
                for event in chunk.events {
                    assembler.on_event(event, &mut out);
                }
            }
            Err(error) => assembler.fail_provider(error, &mut out),
        }
    }
    if !assembler.is_ended() {
        assembler.fail(
            "api_error",
            "The provider closed the answer early.",
            &mut out,
        );
    }
    // The stream ended: dropping it writes the usage event.
    drop(chunks);
    whole(&out)
}

fn sse_response(body: Body) -> Response {
    let mut response = Response::new(body);
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    // Tell proxies in front not to hold the events back.
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

/// `POST /anthropic/v1/messages`.
async fn messages(
    State(gateway): State<Arc<Gateway>>,
    signed: Option<Extension<SignedCall>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut obs = gateway.telemetry.begin(&headers, Wire::Responses);
    let mut ask = Ask::default();
    let signed = signed.map(|Extension(call)| call);
    let forwarded = forward(
        &gateway,
        &headers,
        signed,
        OPERATION,
        true,
        &mut obs,
        || {
            let value: Value = serde_json::from_slice(&body)
                .map_err(|_| GatewayError::InvalidRequest("the body is not JSON"))?;
            let (request, asked) =
                to_responses_request(&value).map_err(GatewayError::InvalidRequest)?;
            ask = asked;
            Ok(request.into())
        },
    )
    .await;
    match forwarded {
        Ok((answer, entry)) => render(answer, &entry, &ask).await,
        Err(error) => {
            // A refusal before or without an answer: the spans end here, with the status the caller sees.
            std::mem::take(&mut obs).finish(&Outcome {
                status: error.status().as_u16(),
                error_type: Some(error.code().to_owned()),
                meta: ResponseMeta::default(),
            });
            error.into_anthropic_response()
        }
    }
}

/// RFC 3339 for Unix seconds, as Anthropic's model list writes `created_at`.
fn rfc3339(seconds: u64) -> String {
    let seconds = i64::try_from(seconds).unwrap_or(0);
    chrono::DateTime::from_timestamp(seconds, 0)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// A catalogue entry as Anthropic's `ModelInfo` (the beta list's, a superset of the stable one's `type`, `id`,
/// `display_name` and `created_at`). What the catalogue does not know (capabilities, deprecation) is null, no model
/// takes a fallback (`allowed_fallback_models` is empty, Anthropic's "not supported"), and every listed model is `active`.
#[must_use]
pub fn model_info(entry: &ModelEntry) -> Value {
    json!({
        "type": "model",
        "id": entry.id,
        "display_name": entry.name,
        "created_at": rfc3339(entry.created),
        "lifecycle": "active",
        "max_input_tokens": entry.context_length,
        "max_tokens": entry.max_completion_tokens,
        "allowed_fallback_models": [],
        "capabilities": null,
        "deprecated_at": null,
        "retires_at": null,
        "line": null,
    })
}

/// The list's paging, as Anthropic names it.
#[derive(Debug, Default, Deserialize)]
struct Page {
    limit: Option<u32>,
    after_id: Option<String>,
    before_id: Option<String>,
}

fn not_found(id: &str) -> Response {
    let status = StatusCode::NOT_FOUND;
    let message = format!(
        "The model `{}` does not exist.",
        id.chars().take(128).collect::<String>()
    );
    json_response(
        status,
        &anthropic_body(status, &message, Some("model_not_found")),
    )
}

/// `GET /anthropic/v1/models`: the catalogue in Anthropic's list shape, paged by `limit` (1 to 1000, 20 by default),
/// `after_id` and `before_id`.
async fn list_models(
    State(gateway): State<Arc<Gateway>>,
    signed: Option<Extension<SignedCall>>,
    page: Result<Query<Page>, QueryRejection>,
) -> Response {
    let Ok(Query(page)) = page else {
        let status = StatusCode::BAD_REQUEST;
        return json_response(
            status,
            &anthropic_body(status, "The query is not valid.", Some("invalid_request")),
        );
    };
    // "More recently released models are listed first" (Anthropic's reference); ties keep the catalogue's id order.
    let caller = crate::api::list_caller(signed.map(|Extension(call)| call));
    let mut models = gateway.catalogue.models(caller.as_ref()).await;
    models.sort_by_key(|m| std::cmp::Reverse(m.created));
    let limit = usize::try_from(page.limit.unwrap_or(20).clamp(1, 1000)).unwrap_or(20);
    let position = |id: &str| models.iter().position(|m| m.id == id);
    let (start, end, has_more) = if let Some(after) = page.after_id.as_deref() {
        let Some(at) = position(after) else {
            return not_found(after);
        };
        let start = at + 1;
        let end = (start + limit).min(models.len());
        (start, end, end < models.len())
    } else if let Some(before) = page.before_id.as_deref() {
        let Some(end) = position(before) else {
            return not_found(before);
        };
        let start = end.saturating_sub(limit);
        (start, end, start > 0)
    } else {
        let end = limit.min(models.len());
        (0, end, end < models.len())
    };
    let data: Vec<Value> = models[start..end].iter().map(|m| model_info(m)).collect();
    let first = data.first().map(|m| m["id"].clone()).unwrap_or(Value::Null);
    let last = data.last().map(|m| m["id"].clone()).unwrap_or(Value::Null);
    Json(json!({"data": data, "has_more": has_more, "first_id": first, "last_id": last}))
        .into_response()
}

/// `GET /anthropic/v1/models/{id}`.
async fn get_model(
    State(gateway): State<Arc<Gateway>>,
    Path(id): Path<String>,
    signed: Option<Extension<SignedCall>>,
) -> Response {
    let caller = crate::api::list_caller(signed.map(|Extension(call)| call));
    if let Err(error) = crate::api::own_gate(&gateway, caller.as_ref(), &id).await {
        return error.into_response();
    }
    match gateway.catalogue.model(caller.as_ref(), &id).await {
        Some(model) => Json(model_info(&model)).into_response(),
        None => not_found(&id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage() -> Usage {
        Usage {
            unreadable: false,
            input_tokens: 1000,
            output_tokens: 500,
            total_tokens: 1500,
            cached_tokens: 400,
            cache_write_tokens: 100,
            reasoning_tokens: None,
        }
    }

    fn done() -> Event {
        Event::Done {
            ending: Ending::Completed,
            meta: ResponseMeta {
                usage: Some(usage()),
                ..ResponseMeta::default()
            },
        }
    }

    fn kinds(events: &[Value]) -> Vec<String> {
        events
            .iter()
            .map(|e| {
                let kind = e["type"].as_str().unwrap_or("").to_owned();
                match e["delta"]["type"].as_str() {
                    Some(delta) if kind == "content_block_delta" => format!("{kind}:{delta}"),
                    _ => match e["content_block"]["type"].as_str() {
                        Some(block) => format!("{kind}:{block}"),
                        None => kind,
                    },
                }
            })
            .collect()
    }

    #[test]
    fn a_request_becomes_responses_items_in_order() {
        let (request, ask) = to_responses_request(&json!({
            "model": "m", "max_tokens": 64, "stream": true,
            "system": [{"type": "text", "text": "be brief"}],
            "metadata": {"user_id": "u"}, "temperature": 0.5, "top_k": 3,
            "stop_sequences": ["END"],
            "tools": [{"name": "get_weather", "description": "w", "input_schema": {"type": "object"}, "cache_control": {"type": "ephemeral"}}],
            "tool_choice": {"type": "any", "disable_parallel_tool_use": true},
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "weather?"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}]},
                {"role": "assistant", "content": [{"type": "thinking", "thinking": "t", "signature": "s"},
                    {"type": "text", "text": "let me look"},
                    {"type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {"city": "Paris"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1",
                    "content": [{"type": "text", "text": "sunny"}]}]}
            ]
        }))
        .expect("carried");
        assert_eq!(
            ask,
            Ask {
                stream: true,
                thinking: false,
                stop_sequences: vec!["END".into()]
            }
        );
        assert_eq!(request["instructions"], "be brief");
        assert_eq!(request["max_output_tokens"], 64);
        assert_eq!(request["tool_choice"], "required");
        assert_eq!(request["parallel_tool_calls"], false);
        assert_eq!(request["tools"][0]["parameters"], json!({"type": "object"}));
        assert!(request.get("metadata").is_none() && request.get("top_k").is_none());
        let input = request["input"].as_array().unwrap();
        let types: Vec<_> = input.iter().map(|i| i["type"].as_str().unwrap()).collect();
        assert_eq!(
            types,
            [
                "message",
                "message",
                "function_call",
                "function_call_output"
            ]
        );
        assert_eq!(
            input[0]["content"][1]["image_url"],
            "data:image/png;base64,AAAA"
        );
        assert_eq!(input[1]["content"][0]["type"], "output_text");
        assert_eq!(input[2]["arguments"], "{\"city\":\"Paris\"}");
        assert_eq!(input[3]["output"], "sunny");
    }

    #[test]
    fn what_the_gateway_does_not_carry_is_refused() {
        let base = |extra: Value| {
            let mut body = json!({"model": "m", "max_tokens": 8, "messages": [{"role": "user", "content": "hi"}]});
            for (k, v) in extra.as_object().unwrap() {
                body[k] = v.clone();
            }
            to_responses_request(&body)
        };
        assert!(base(json!({})).is_ok());
        assert!(base(json!({"max_tokens": null})).is_err());
        assert!(
            base(json!({"tools": [{"type": "web_search_20250305", "name": "web_search"}]}))
                .is_err()
        );
        assert!(base(json!({"output_config": {"format": {"type": "json_schema"}}})).is_err());
        assert!(base(json!({"mcp_servers": []})).is_err());
        assert!(
            base(json!({"messages": [{"role": "user", "content": [{"type": "document"}]}]}))
                .is_err()
        );
        let (request, ask) =
            base(json!({"thinking": {"type": "adaptive"}, "output_config": {"effort": "high"}}))
                .unwrap();
        assert!(ask.thinking);
        assert_eq!(
            request["reasoning"],
            json!({"summary": "auto", "effort": "high"})
        );
    }

    #[test]
    fn a_stop_sequence_split_across_pieces_is_found() {
        let mut scanner = StopScanner::new(vec!["STOP".into()]);
        let (a, none) = scanner.push("hello ST");
        assert_eq!((a.as_str(), none), ("hello", None));
        let (b, reached) = scanner.push("OP and more");
        assert_eq!((b.as_str(), reached.as_deref()), (" ", Some("STOP")));
        let mut plain = StopScanner::new(Vec::new());
        assert_eq!(plain.push("é").0, "é");
    }

    #[test]
    fn the_events_follow_the_documented_order() {
        let ask = Ask {
            stream: true,
            thinking: true,
            stop_sequences: Vec::new(),
        };
        let mut asm = Assembler::new(&ask, "m".into());
        let mut out = Vec::new();
        asm.start(&mut out);
        for event in [
            Event::Reasoning("hm".into()),
            Event::Text("the ".into()),
            Event::Text("answer".into()),
            Event::ToolCall {
                call_id: "c1".into(),
                name: "f".into(),
                arguments: "{\"a\":1}".into(),
            },
            done(),
        ] {
            asm.on_event(event, &mut out);
        }
        assert_eq!(
            kinds(&out),
            [
                "message_start",
                "ping",
                "content_block_start:thinking",
                "content_block_delta:thinking_delta",
                "content_block_stop",
                "content_block_start:text",
                "content_block_delta:text_delta",
                "content_block_delta:text_delta",
                "content_block_stop",
                "content_block_start:tool_use",
                "content_block_delta:input_json_delta",
                "content_block_stop",
                "message_delta",
                "message_stop",
            ]
        );
        let message = accumulate(&out).unwrap();
        assert_eq!(message["stop_reason"], "tool_use");
        assert_eq!(message["content"][1]["text"], "the answer");
        assert_eq!(message["content"][2]["input"], json!({"a": 1}));
        assert_eq!(
            message["usage"],
            json!({"input_tokens": 500, "cache_creation_input_tokens": 100, "cache_read_input_tokens": 400, "output_tokens": 500})
        );
    }

    #[test]
    fn a_stop_sequence_ends_the_text_and_names_itself() {
        let ask = Ask {
            stream: false,
            thinking: false,
            stop_sequences: vec!["\n\nHuman:".into()],
        };
        let mut asm = Assembler::new(&ask, "m".into());
        let mut out = Vec::new();
        asm.start(&mut out);
        for event in [
            Event::Reasoning("dropped: thinking was not asked".into()),
            Event::Text("yes.\n\nHu".into()),
            Event::Text("man: more".into()),
            Event::Text("ignored".into()),
            done(),
        ] {
            asm.on_event(event, &mut out);
        }
        let message = accumulate(&out).unwrap();
        assert_eq!(
            message["content"],
            json!([{"type": "text", "text": "yes."}])
        );
        assert_eq!(message["stop_reason"], "stop_sequence");
        assert_eq!(message["stop_sequence"], "\n\nHuman:");
    }

    #[test]
    fn a_failure_is_an_error_event_and_nothing_follows() {
        let mut asm = Assembler::new(&Ask::default(), "m".into());
        let mut out = Vec::new();
        asm.on_event(Event::Text("par".into()), &mut out);
        asm.on_event(
            Event::Failed {
                meta: ResponseMeta::default(),
            },
            &mut out,
        );
        asm.on_event(done(), &mut out);
        assert_eq!(out.last().unwrap()["type"], "error");
        assert_eq!(out.last().unwrap()["error"]["type"], "api_error");
        assert!(accumulate(&out).is_err());
    }

    #[test]
    fn a_whole_responses_object_becomes_events() {
        let events = events_of_response(
            br#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},
            "output":[{"type":"message","content":[{"type":"output_text","text":"hi"}]},
            {"type":"function_call","call_id":"c","name":"f","arguments":"{}"}],
            "usage":{"input_tokens":3,"output_tokens":2}}"#,
        );
        assert_eq!(events[0], Event::Text("hi".into()));
        assert!(matches!(events[1], Event::ToolCall { .. }));
        assert!(matches!(
            events[2],
            Event::Done {
                ending: Ending::Length,
                ..
            }
        ));
    }

    #[test]
    fn a_model_is_listed_in_anthropics_shape() {
        assert_eq!(rfc3339(1_790_000_000), "2026-09-21T14:13:20Z");
    }
}

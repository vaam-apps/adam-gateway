//! The Chat Completions wire, toward a provider (ADR-0058, amended 2026-12-02): the three translations at the
//! edge of the gateway. A Responses request becomes a Chat Completions request; the provider's chunk stream
//! becomes the gateway's [`Event`]s; the events become the Responses SSE stream (or the whole Responses
//! object) the front door answers with. Nothing translates one provider wire to another directly.
//!
//! Provider facts (field names, usage, reasoning) were read on 2026-12-02 from each provider's docs and are
//! in ADR-0058 with their sources. The differences that matter are config, not code: [`ChatFlavour`].

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::event::{Chunk, Ending, Event, WireDecoder};
use crate::tokens::{ResponseMeta, Usage};

/// How a provider takes the reasoning effort.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningParam {
    /// `reasoning_effort: "high"` (OpenAI, DeepInfra, Fireworks, llama.cpp, Mistral).
    #[default]
    ReasoningEffort,
    /// `reasoning: {"effort": "high"}` (OpenRouter).
    ReasoningObject,
    /// The provider takes none: the effort is dropped.
    None,
}

/// How a provider names the output limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MaxTokensParam {
    /// `max_tokens`, which every provider read accepts.
    #[default]
    MaxTokens,
    /// `max_completion_tokens` (OpenAI's own reasoning models need it).
    MaxCompletionTokens,
}

/// What differs between providers that speak Chat Completions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChatFlavour {
    /// How the effort goes.
    pub reasoning: ReasoningParam,
    /// The limit's name.
    pub max_tokens: MaxTokensParam,
    /// Whether to send `stream_options.include_usage` (OpenAI and llama.cpp need it; whether the others
    /// accept it is *unverified*, so it is configurable).
    pub include_usage: bool,
}

impl Default for ChatFlavour {
    fn default() -> Self {
        Self {
            reasoning: ReasoningParam::default(),
            max_tokens: MaxTokensParam::default(),
            include_usage: true,
        }
    }
}

/// A Responses request the provider's wire cannot carry. Names no value.
pub type Unsupported = &'static str;

fn content_text(parts: &[Value]) -> Result<Value, Unsupported> {
    let mut texts = Vec::new();
    let mut out = Vec::new();
    for part in parts {
        match part.get("type").and_then(Value::as_str) {
            Some("input_text" | "output_text" | "text") => {
                let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                texts.push(text.to_owned());
                out.push(json!({"type": "text", "text": text}));
            }
            Some("input_image") => {
                let url = part
                    .get("image_url")
                    .and_then(Value::as_str)
                    .ok_or("an input_image without an image_url")?;
                out.push(json!({"type": "image_url", "image_url": {"url": url}}));
            }
            _ => return Err("an input content part this provider's wire cannot carry"),
        }
    }
    // Text only is a plain string: the widest-accepted form.
    if out.len() == texts.len() {
        Ok(Value::String(texts.join("")))
    } else {
        Ok(Value::Array(out))
    }
}

/// A Responses request as a Chat Completions request (always streamed: the gateway collects the stream for a
/// caller that did not ask for one).
///
/// # Errors
/// [`Unsupported`] for what Chat Completions has no place for: server-held state, hosted tools, odd parts.
pub fn to_chat_request(
    body: &Map<String, Value>,
    flavour: ChatFlavour,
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
    let mut messages: Vec<Value> = Vec::new();
    if let Some(text) = body.get("instructions").and_then(Value::as_str) {
        messages.push(json!({"role": "system", "content": text}));
    }
    match body.get("input") {
        Some(Value::String(text)) => messages.push(json!({"role": "user", "content": text})),
        Some(Value::Array(items)) => {
            for item in items {
                match item
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("message")
                {
                    "message" => {
                        let role = match item.get("role").and_then(Value::as_str) {
                            Some("developer") => "system",
                            Some(role @ ("user" | "assistant" | "system")) => role,
                            _ => return Err("a message with no usable role"),
                        };
                        let content = match item.get("content") {
                            Some(Value::String(text)) => Value::String(text.clone()),
                            Some(Value::Array(parts)) => content_text(parts)?,
                            _ => return Err("a message with no content"),
                        };
                        messages.push(json!({"role": role, "content": content}));
                    }
                    "function_call" => {
                        let call = json!({
                            "id": item.get("call_id").cloned().unwrap_or(Value::Null),
                            "type": "function",
                            "function": {
                                "name": item.get("name").cloned().unwrap_or(Value::Null),
                                "arguments": item.get("arguments").cloned().unwrap_or_else(|| json!("{}")),
                            }
                        });
                        // Consecutive calls are one assistant turn.
                        if let Some(last) = messages.last_mut()
                            && last["role"] == "assistant"
                            && let Some(calls) =
                                last.get_mut("tool_calls").and_then(Value::as_array_mut)
                        {
                            calls.push(call);
                        } else {
                            messages.push(
                                json!({"role": "assistant", "content": null, "tool_calls": [call]}),
                            );
                        }
                    }
                    "function_call_output" => {
                        let output = match item.get("output") {
                            Some(Value::String(text)) => text.clone(),
                            Some(other) => other.to_string(),
                            None => String::new(),
                        };
                        messages.push(json!({
                            "role": "tool",
                            "tool_call_id": item.get("call_id").cloned().unwrap_or(Value::Null),
                            "content": output,
                        }));
                    }
                    // The model's earlier reasoning is not replayable on this wire.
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
    if flavour.include_usage {
        out.insert("stream_options".into(), json!({"include_usage": true}));
    }
    for key in ["temperature", "top_p", "parallel_tool_calls"] {
        if let Some(value) = body.get(key).filter(|v| !v.is_null()) {
            out.insert(key.into(), value.clone());
        }
    }
    if let Some(limit) = body.get("max_output_tokens").filter(|v| !v.is_null()) {
        let name = match flavour.max_tokens {
            MaxTokensParam::MaxTokens => "max_tokens",
            MaxTokensParam::MaxCompletionTokens => "max_completion_tokens",
        };
        out.insert(name.into(), limit.clone());
    }
    if let Some(effort) = body
        .get("reasoning")
        .and_then(|r| r.get("effort"))
        .and_then(Value::as_str)
    {
        match flavour.reasoning {
            ReasoningParam::ReasoningEffort => {
                out.insert("reasoning_effort".into(), json!(effort));
            }
            ReasoningParam::ReasoningObject => {
                out.insert("reasoning".into(), json!({"effort": effort}));
            }
            ReasoningParam::None => {}
        }
    }
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        let mut converted = Vec::new();
        for tool in tools {
            if tool.get("type").and_then(Value::as_str) != Some("function") {
                return Err("a hosted tool (only function tools cross to Chat Completions)");
            }
            let mut function = Map::new();
            for key in ["name", "description", "parameters", "strict"] {
                if let Some(value) = tool.get(key) {
                    function.insert(key.into(), value.clone());
                }
            }
            converted.push(json!({"type": "function", "function": function}));
        }
        if !converted.is_empty() {
            out.insert("tools".into(), Value::Array(converted));
        }
    }
    match body.get("tool_choice") {
        Some(Value::String(choice)) => {
            out.insert("tool_choice".into(), json!(choice));
        }
        Some(Value::Object(choice))
            if choice.get("type").and_then(Value::as_str) == Some("function") =>
        {
            out.insert(
                "tool_choice".into(),
                json!({"type": "function", "function": {"name": choice.get("name").cloned().unwrap_or(Value::Null)}}),
            );
        }
        Some(Value::Null) | None => {}
        Some(_) => return Err("a tool_choice this provider's wire cannot carry"),
    }
    if let Some(format) = body.get("text").and_then(|t| t.get("format")) {
        match format.get("type").and_then(Value::as_str) {
            Some("json_object") => {
                out.insert("response_format".into(), json!({"type": "json_object"}));
            }
            Some("json_schema") => {
                let mut schema = Map::new();
                for key in ["name", "schema", "strict", "description"] {
                    if let Some(value) = format.get(key) {
                        schema.insert(key.into(), value.clone());
                    }
                }
                out.insert(
                    "response_format".into(),
                    json!({"type": "json_schema", "json_schema": schema}),
                );
            }
            _ => {}
        }
    }
    Ok(Value::Object(out))
}

#[derive(Default)]
struct PendingCall {
    id: String,
    name: String,
    arguments: String,
    /// The arguments came as one JSON object (Mistral): nothing is appended to them or replaces them.
    whole: bool,
}

/// Reads a Chat Completions chunk stream into [`Event`]s. Holds one answer's state: the tool calls still
/// being assembled, the finish reason, the usage.
#[derive(Default)]
pub struct ChatDecoder {
    started: bool,
    id: Option<String>,
    model: Option<String>,
    tier: Option<String>,
    calls: BTreeMap<u64, PendingCall>,
    finish: Option<String>,
    usage: Option<Usage>,
    done: bool,
}

fn short(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|v| v.len() <= 256)
        .map(str::to_owned)
}

impl ChatDecoder {
    /// A decoder that has seen nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the answer has ended (`Done` or `Failed` was produced).
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// One SSE `data:` payload.
    pub fn feed(&mut self, data: &[u8]) -> Vec<Event> {
        let mut events = Vec::new();
        if self.done {
            return events;
        }
        if data.trim_ascii() == b"[DONE]" {
            self.end(true, &mut events);
            return events;
        }
        let Ok(chunk) = serde_json::from_slice::<Value>(data) else {
            return events;
        };
        // A mid-stream error: a chunk with a top-level `error` (OpenRouter sends it after a 200).
        if chunk.get("error").is_some_and(Value::is_object) {
            self.done = true;
            events.push(Event::Failed {
                meta: ResponseMeta::default(),
            });
            return events;
        }
        self.id = short(chunk.get("id")).or_else(|| self.id.take());
        self.model = short(chunk.get("model")).or_else(|| self.model.take());
        self.tier = short(chunk.get("service_tier")).or_else(|| self.tier.take());
        if !self.started {
            self.started = true;
            events.push(Event::Created {
                id: self.id.clone(),
                created: chunk.get("created").and_then(Value::as_u64),
                meta: ResponseMeta {
                    id: self.id.clone(),
                    model: self.model.clone(),
                    ..ResponseMeta::default()
                },
            });
        }
        if let Some(usage) = chunk
            .get("usage")
            .filter(|u| u.is_object())
            .and_then(Usage::from_chat)
        {
            self.usage = Some(usage);
        }
        // The usage chunk has no choice (OpenAI, llama.cpp, Fireworks) or one with an empty delta (OpenRouter).
        let Some(choice) = chunk.get("choices").and_then(|c| c.get(0)) else {
            return events;
        };
        if let Some(delta) = choice.get("delta") {
            self.delta(delta, &mut events);
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish = Some(reason.to_owned());
        }
        events
    }

    fn delta(&mut self, delta: &Value, events: &mut Vec<Event>) {
        match delta.get("content") {
            Some(Value::String(text)) if !text.is_empty() => {
                events.push(Event::Text(text.clone()));
            }
            // Mistral: an array of typed chunks, `text` and `thinking` (verified 2026-12-02).
            Some(Value::Array(parts)) => {
                for part in parts {
                    match part.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(text) = part
                                .get("text")
                                .and_then(Value::as_str)
                                .filter(|t| !t.is_empty())
                            {
                                events.push(Event::Text(text.to_owned()));
                            }
                        }
                        Some("thinking") => match part.get("thinking") {
                            Some(Value::String(text)) if !text.is_empty() => {
                                events.push(Event::Reasoning(text.clone()));
                            }
                            Some(Value::Array(pieces)) => {
                                for piece in pieces {
                                    if let Some(text) = piece
                                        .get("text")
                                        .and_then(Value::as_str)
                                        .filter(|t| !t.is_empty())
                                    {
                                        events.push(Event::Reasoning(text.to_owned()));
                                    }
                                }
                            }
                            _ => {}
                        },
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        // Reasoning text: `reasoning_content` (Fireworks, llama.cpp, some Together models) or `reasoning`
        // (other Together models); OpenRouter sends `reasoning_details` beside a `reasoning` string, so the
        // details are read only when no string came (never twice).
        let string = ["reasoning_content", "reasoning"].iter().find_map(|k| {
            delta
                .get(*k)
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
        });
        if let Some(text) = string {
            events.push(Event::Reasoning(text.to_owned()));
        } else if let Some(details) = delta.get("reasoning_details").and_then(Value::as_array) {
            for item in details {
                let text = item
                    .get("text")
                    .or_else(|| item.get("summary"))
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty());
                if let Some(text) = text {
                    events.push(Event::Reasoning(text.to_owned()));
                }
            }
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for (position, call) in calls.iter().enumerate() {
                let mut index = call
                    .get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(position as u64);
                // Mistral's `index` defaults to 0 and `id` is optional (read 2026-12-02): two calls that both say
                // index 0 are told apart by their ids, never merged into one call with two names.
                if let Some(id) = call.get("id").and_then(Value::as_str)
                    && self
                        .calls
                        .get(&index)
                        .is_some_and(|held| !held.id.is_empty() && held.id != id)
                {
                    index = self.calls.keys().next_back().map_or(0, |last| last + 1);
                }
                let pending = self.calls.entry(index).or_default();
                // `id` and `name` come on the first piece only (llama.cpp), `arguments` in pieces.
                if let Some(id) = call.get("id").and_then(Value::as_str) {
                    pending.id = id.to_owned();
                }
                if let Some(function) = call.get("function") {
                    if let Some(name) = function.get("name").and_then(Value::as_str) {
                        pending.name.push_str(name);
                    }
                    match function.get("arguments") {
                        Some(Value::String(arguments)) if !pending.whole => {
                            pending.arguments.push_str(arguments);
                        }
                        // Mistral's schema allows the arguments as a JSON object, not a string (read 2026-12-02).
                        // It is taken only as the first piece of a call, so it never replaces string pieces already
                        // held, and string pieces after it are not appended onto serialized JSON.
                        Some(arguments @ Value::Object(_)) if pending.arguments.is_empty() => {
                            pending.arguments = arguments.to_string();
                            pending.whole = true;
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    /// The stream's bytes ended. An answer that had a finish reason ends here even without `[DONE]`;
    /// one that had none was cut, and produces nothing.
    pub fn finish(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        if !self.done && self.finish.is_some() {
            self.end(false, &mut events);
        }
        events
    }

    fn end(&mut self, explicit: bool, events: &mut Vec<Event>) {
        self.done = true;
        if !self.started {
            // `[DONE]` with nothing before it is not an answer.
            return;
        }
        let reason = self
            .finish
            .clone()
            .or_else(|| explicit.then(|| "stop".to_owned()))
            .unwrap_or_default();
        for call in std::mem::take(&mut self.calls).into_values() {
            events.push(if call.name.is_empty() {
                Event::Malformed
            } else {
                Event::ToolCall {
                    call_id: call.id,
                    name: call.name,
                    arguments: call.arguments,
                }
            });
        }
        let meta = ResponseMeta {
            usage: self.usage,
            id: self.id.clone(),
            model: self.model.clone(),
            service_tier: self.tier.clone(),
            finish_reasons: vec![
                match reason.as_str() {
                    "model_length" => "length",
                    "stop" | "tool_calls" | "length" | "content_filter" | "error" => {
                        reason.as_str()
                    }
                    _ => "incomplete",
                }
                .to_owned(),
            ],
        };
        events.push(match reason.as_str() {
            "error" => Event::Failed { meta },
            "length" | "model_length" => Event::Done {
                ending: Ending::Length,
                meta,
            },
            "stop" | "tool_calls" | "function_call" => Event::Done {
                ending: Ending::Completed,
                meta,
            },
            _ => Event::Done {
                ending: Ending::Incomplete,
                meta,
            },
        });
    }
}

impl WireDecoder for ChatDecoder {
    fn feed(&mut self, data: &[u8]) -> Vec<Event> {
        Self::feed(self, data)
    }
    fn finish(&mut self) -> Vec<Event> {
        Self::finish(self)
    }
    fn is_done(&self) -> bool {
        Self::is_done(self)
    }
}

/// The settings of a create that a Responses object repeats, each with the value OpenAI shows when the create left it out.
/// `null` stands where only the provider knows the value (its default `temperature`, say).
pub const ECHOED: [(&str, &str); 16] = [
    ("background", "false"),
    ("instructions", "null"),
    ("max_output_tokens", "null"),
    ("max_tool_calls", "null"),
    ("metadata", "{}"),
    ("parallel_tool_calls", "true"),
    ("previous_response_id", "null"),
    ("reasoning", r#"{"effort": null, "summary": null}"#),
    ("service_tier", "null"),
    ("store", "true"),
    ("temperature", "null"),
    ("text", r#"{"format": {"type": "text"}}"#),
    ("tool_choice", r#""auto""#),
    ("tools", "[]"),
    ("top_p", "null"),
    ("truncation", r#""disabled""#),
];

/// The [`ECHOED`] fields of a create: its own value, or the default.
fn echoed(request: &Map<String, Value>) -> Map<String, Value> {
    ECHOED
        .iter()
        .map(|(name, default)| {
            let value = request
                .get(*name)
                .cloned()
                .unwrap_or_else(|| serde_json::from_str(default).unwrap_or(Value::Null));
            ((*name).to_owned(), value)
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Open {
    Reasoning,
    Message,
}

/// Renders [`Event`]s as the Responses API's streaming events and, at the end, as its whole response object.
#[derive(Default)]
pub struct ResponsesRenderer {
    seq: u64,
    started: bool,
    id: String,
    model: String,
    created_at: u64,
    open: Option<Open>,
    text: String,
    reasoning: String,
    output: Vec<Value>,
    counter: u64,
    item_id: String,
    final_response: Option<Value>,
    echo: Map<String, Value>,
}

type Rendered = Vec<(String, Value)>;

impl ResponsesRenderer {
    /// A renderer for the model name the caller used. The answer's id is the gateway's own, `resp_` and a simple UUID
    /// (ADR-AG-0001, decision 5): an upstream's id (`chatcmpl-…`, `msg_…`, Gemini's) never names a Responses object.
    #[must_use]
    pub fn new(model: &str) -> Self {
        Self {
            model: model.to_owned(),
            id: crate::store::new_response_id(),
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            ..Self::default()
        }
    }

    /// The same, repeating the create's settings in the answer, as a Responses upstream does: `instructions`, `tools`,
    /// `temperature` and the rest ([`ECHOED`]).
    #[must_use]
    pub fn echoing(mut self, request: &Map<String, Value>) -> Self {
        self.echo = echoed(request);
        self
    }

    /// The whole `response` object, once the answer ended.
    #[must_use]
    pub fn response(&self) -> Option<&Value> {
        self.final_response.as_ref()
    }

    fn emit(&mut self, out: &mut Rendered, kind: &str, mut body: Value) {
        body["type"] = json!(kind);
        body["sequence_number"] = json!(self.seq);
        self.seq += 1;
        out.push((kind.to_owned(), body));
    }

    fn envelope(&self, status: &str) -> Value {
        let mut response = json!({"id": self.id, "object": "response", "created_at": self.created_at,
            "model": self.model, "status": status, "error": null, "incomplete_details": null,
            "output": self.output, "usage": null});
        if let Some(object) = response.as_object_mut() {
            for (name, value) in &self.echo {
                object.insert(name.clone(), value.clone());
            }
        }
        response
    }

    fn start(&mut self, out: &mut Rendered) {
        if self.started {
            return;
        }
        self.started = true;
        let response = self.envelope("in_progress");
        self.emit(
            out,
            "response.created",
            json!({"response": response.clone()}),
        );
        self.emit(out, "response.in_progress", json!({"response": response}));
    }

    fn next_item(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!(
            "{prefix}_{}_{}",
            self.id.trim_start_matches("resp_"),
            self.counter
        )
    }

    fn close(&mut self, out: &mut Rendered) {
        let index = self.output.len();
        let id = self.item_id.clone();
        match self.open.take() {
            Some(Open::Message) => {
                let text = std::mem::take(&mut self.text);
                let part = json!({"type": "output_text", "text": text, "annotations": []});
                self.emit(
                    out,
                    "response.output_text.done",
                    json!({"item_id": id, "output_index": index, "content_index": 0, "text": text}),
                );
                self.emit(
                    out,
                    "response.content_part.done",
                    json!({"item_id": id, "output_index": index, "content_index": 0, "part": part}),
                );
                let item = json!({"id": id, "type": "message", "status": "completed", "role": "assistant", "content": [part]});
                self.emit(
                    out,
                    "response.output_item.done",
                    json!({"output_index": index, "item": item.clone()}),
                );
                self.output.push(item);
            }
            Some(Open::Reasoning) => {
                let text = std::mem::take(&mut self.reasoning);
                let part = json!({"type": "summary_text", "text": text});
                self.emit(
                    out,
                    "response.reasoning_summary_text.done",
                    json!({"item_id": id, "output_index": index, "summary_index": 0, "text": text}),
                );
                self.emit(
                    out,
                    "response.reasoning_summary_part.done",
                    json!({"item_id": id, "output_index": index, "summary_index": 0, "part": part}),
                );
                let item = json!({"id": id, "type": "reasoning", "summary": [part]});
                self.emit(
                    out,
                    "response.output_item.done",
                    json!({"output_index": index, "item": item.clone()}),
                );
                self.output.push(item);
            }
            None => {}
        }
    }

    /// Render one event.
    pub fn push(&mut self, event: &Event) -> Rendered {
        let mut out = Vec::new();
        match event {
            Event::Created { created, .. } => {
                if let Some(created) = created {
                    self.created_at = *created;
                }
                self.start(&mut out);
            }
            Event::Text(delta) => {
                self.start(&mut out);
                if self.open != Some(Open::Message) {
                    self.close(&mut out);
                    self.item_id = self.next_item("msg");
                    self.open = Some(Open::Message);
                    let index = self.output.len();
                    let id = self.item_id.clone();
                    self.emit(&mut out, "response.output_item.added", json!({"output_index": index,
                        "item": {"id": id, "type": "message", "status": "in_progress", "role": "assistant", "content": []}}));
                    self.emit(
                        &mut out,
                        "response.content_part.added",
                        json!({"item_id": id, "output_index": index, "content_index": 0,
                        "part": {"type": "output_text", "text": "", "annotations": []}}),
                    );
                }
                self.text.push_str(delta);
                let (index, id) = (self.output.len(), self.item_id.clone());
                self.emit(&mut out, "response.output_text.delta", json!({"item_id": id, "output_index": index, "content_index": 0, "delta": delta}));
            }
            Event::Reasoning(delta) => {
                self.start(&mut out);
                if self.open != Some(Open::Reasoning) {
                    self.close(&mut out);
                    self.item_id = self.next_item("rs");
                    self.open = Some(Open::Reasoning);
                    let index = self.output.len();
                    let id = self.item_id.clone();
                    self.emit(
                        &mut out,
                        "response.output_item.added",
                        json!({"output_index": index,
                        "item": {"id": id, "type": "reasoning", "summary": []}}),
                    );
                    self.emit(
                        &mut out,
                        "response.reasoning_summary_part.added",
                        json!({"item_id": id, "output_index": index, "summary_index": 0,
                        "part": {"type": "summary_text", "text": ""}}),
                    );
                }
                self.reasoning.push_str(delta);
                let (index, id) = (self.output.len(), self.item_id.clone());
                self.emit(&mut out, "response.reasoning_summary_text.delta", json!({"item_id": id, "output_index": index, "summary_index": 0, "delta": delta}));
            }
            Event::ToolCall {
                call_id,
                name,
                arguments,
            } => {
                self.start(&mut out);
                self.close(&mut out);
                let id = self.next_item("fc");
                let index = self.output.len();
                self.emit(&mut out, "response.output_item.added", json!({"output_index": index,
                    "item": {"id": id, "type": "function_call", "status": "in_progress", "call_id": call_id, "name": name, "arguments": ""}}));
                self.emit(
                    &mut out,
                    "response.function_call_arguments.delta",
                    json!({"item_id": id, "output_index": index, "delta": arguments}),
                );
                self.emit(&mut out, "response.function_call_arguments.done", json!({"item_id": id, "output_index": index, "name": name, "arguments": arguments}));
                let item = json!({"id": id, "type": "function_call", "status": "completed", "call_id": call_id, "name": name, "arguments": arguments});
                self.emit(
                    &mut out,
                    "response.output_item.done",
                    json!({"output_index": index, "item": item.clone()}),
                );
                self.output.push(item);
            }
            Event::Done { ending, meta } => {
                self.start(&mut out);
                self.close(&mut out);
                let (kind, status) = match ending {
                    Ending::Completed => ("response.completed", "completed"),
                    Ending::Length | Ending::Incomplete => ("response.incomplete", "incomplete"),
                };
                let mut response = self.envelope(status);
                if let Some(model) = &meta.model {
                    response["model"] = json!(model);
                }
                if let Some(usage) = &meta.usage {
                    response["usage"] = usage.to_responses_json();
                }
                if let Some(tier) = &meta.service_tier {
                    response["service_tier"] = json!(tier);
                }
                if *ending != Ending::Completed {
                    let reason = if *ending == Ending::Length {
                        "max_output_tokens"
                    } else {
                        "content_filter"
                    };
                    response["incomplete_details"] = json!({"reason": reason});
                }
                self.final_response = Some(response.clone());
                self.emit(&mut out, kind, json!({"response": response}));
            }
            Event::Failed { .. } => {
                self.start(&mut out);
                self.close(&mut out);
                let mut response = self.envelope("failed");
                response["error"] =
                    json!({"code": "server_error", "message": "The provider failed the call."});
                self.final_response = Some(response.clone());
                self.emit(&mut out, "response.failed", json!({"response": response}));
            }
            Event::Malformed | Event::Other | Event::Progress { .. } => {}
        }
        out
    }

    /// The events as one chunk: their Responses SSE rendering and the events themselves.
    pub fn chunk(&mut self, events: Vec<Event>) -> Chunk {
        let mut raw = String::new();
        for event in &events {
            for (name, body) in self.push(event) {
                raw.push_str("event: ");
                raw.push_str(&name);
                raw.push_str("\ndata: ");
                raw.push_str(&body.to_string());
                raw.push_str("\n\n");
            }
        }
        Chunk {
            raw: raw.into(),
            events,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(stream: &str) -> Vec<Event> {
        let mut decoder = ChatDecoder::new();
        let mut events = Vec::new();
        for block in stream.split("\n\n").filter(|b| !b.is_empty()) {
            if let Some(data) = block.lines().find_map(|l| l.strip_prefix("data: ")) {
                events.extend(decoder.feed(data.as_bytes()));
            }
        }
        events.extend(decoder.finish());
        events
    }

    #[test]
    fn an_openai_stream_with_a_usage_chunk_and_no_choice() {
        let events = decode(concat!(
            "data: {\"id\":\"c1\",\"model\":\"m\",\"created\":5,\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"he\"}}]}\n\n",
            "data: {\"id\":\"c1\",\"choices\":[{\"delta\":{\"content\":\"llo\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":4,\"total_tokens\":14,\"prompt_tokens_details\":{\"cached_tokens\":6},\"completion_tokens_details\":{\"reasoning_tokens\":1}}}\n\n",
            "data: [DONE]\n\n",
        ));
        assert!(
            matches!(&events[0], Event::Created { id: Some(id), created: Some(5), .. } if id == "c1")
        );
        assert_eq!(events[1], Event::Text("he".into()));
        assert_eq!(events[2], Event::Text("llo".into()));
        let Event::Done { ending, meta } = &events[3] else {
            panic!("{events:?}")
        };
        assert_eq!(*ending, Ending::Completed);
        let usage = meta.usage.expect("usage");
        assert_eq!(
            (
                usage.input_tokens,
                usage.cached_tokens,
                usage.reasoning_tokens
            ),
            (10, 6, Some(1))
        );
        assert_eq!(meta.finish_reasons, ["stop"]);
    }

    #[test]
    fn openrouter_sends_the_usage_on_a_choice_with_an_empty_delta_a_keep_alive_and_reasoning_details_twice()
     {
        let events = decode(concat!(
            "data: {\"id\":\"o1\",\"choices\":[{\"delta\":{\"reasoning\":\"hm\",\"reasoning_details\":[{\"type\":\"reasoning.text\",\"text\":\"hm\"}]}}]}\n\n",
            "data: {\"id\":\"o1\",\"choices\":[{\"delta\":{\"reasoning_details\":[{\"type\":\"reasoning.summary\",\"summary\":\"only details\"}]}}]}\n\n",
            "data: {\"id\":\"o1\",\"choices\":[{\"delta\":{\"content\":\"x\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"id\":\"o1\",\"choices\":[{\"delta\":{}}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"cost\":0.1}}\n\n",
            "data: [DONE]\n\n",
        ));
        let reasoning: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::Reasoning(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            reasoning,
            ["hm", "only details"],
            "details are read only when no string came"
        );
        assert!(matches!(events.last(), Some(Event::Done { meta, .. }) if meta.usage.is_some()));
    }

    #[test]
    fn a_tool_call_in_pieces_is_one_event_and_a_mid_stream_error_fails() {
        let events = decode(concat!(
            "data: {\"id\":\"t\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"get\",\"arguments\":\"\"}}]}}]}\n\n",
            "data: {\"id\":\"t\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"a\\\":\"}}]}}]}\n\n",
            "data: {\"id\":\"t\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"1}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        ));
        assert!(events.contains(&Event::ToolCall {
            call_id: "call_1".into(),
            name: "get".into(),
            arguments: "{\"a\":1}".into()
        }));
        assert!(
            matches!(
                events.last(),
                Some(Event::Done {
                    ending: Ending::Completed,
                    ..
                })
            ),
            "ends without [DONE] after a finish reason"
        );
        let failed = decode(
            "data: {\"id\":\"t\",\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\ndata: {\"error\":{\"message\":\"x\"}}\n\n",
        );
        assert!(matches!(failed.last(), Some(Event::Failed { .. })));
        assert!(
            decode("data: {\"id\":\"t\",\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n")
                .iter()
                .all(|e| !e.is_terminal()),
            "a cut stream is not an answer"
        );
    }

    #[test]
    fn a_mistral_content_array_has_thinking_then_text() {
        let events = decode(concat!(
            "data: {\"id\":\"m\",\"choices\":[{\"delta\":{\"content\":[{\"type\":\"thinking\",\"thinking\":[{\"type\":\"text\",\"text\":\"hmm\"}]}]}}]}\n\n",
            "data: {\"id\":\"m\",\"choices\":[{\"delta\":{\"content\":[{\"type\":\"thinking\",\"thinking\":[],\"closed\":true},{\"type\":\"text\",\"text\":\"hi\"}]}}]}\n\n",
            "data: {\"id\":\"m\",\"choices\":[{\"delta\":{\"content\":\" there\"},\"finish_reason\":\"model_length\"}]}\n\n",
        ));
        assert_eq!(events[1], Event::Reasoning("hmm".into()));
        assert_eq!(events[2], Event::Text("hi".into()));
        assert_eq!(events[3], Event::Text(" there".into()));
        assert!(matches!(
            events.last(),
            Some(Event::Done {
                ending: Ending::Length,
                ..
            })
        ));
    }

    #[test]
    fn a_mistral_tool_call_may_carry_its_arguments_as_an_object() {
        let events = decode(concat!(
            "data: {\"id\":\"m\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"abc123xyz\",\"index\":0,\"function\":{\"name\":\"get\",\"arguments\":{\"a\":1}}}]},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2,\"total_tokens\":7,\"prompt_tokens_details\":{\"cached_tokens\":3}}}\n\n",
            "data: [DONE]\n\n",
        ));
        assert!(events.contains(&Event::ToolCall {
            call_id: "abc123xyz".into(),
            name: "get".into(),
            arguments: "{\"a\":1}".into()
        }));
        // Usage on the finish chunk itself, with a choice, is read too.
        assert!(
            matches!(events.last(), Some(Event::Done { meta, .. }) if meta.usage.map(|u| u.cached_tokens) == Some(3))
        );
    }

    #[test]
    fn two_calls_that_both_say_index_zero_stay_two_calls() {
        let events = decode(concat!(
            "data: {\"id\":\"m\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"c1\",\"index\":0,\"function\":{\"name\":\"get\",\"arguments\":{\"a\":1}}},{\"id\":\"c2\",\"index\":0,\"function\":{\"name\":\"put\",\"arguments\":{\"b\":2}}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ));
        let calls: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::ToolCall {
                    call_id,
                    name,
                    arguments,
                } => Some((call_id.as_str(), name.as_str(), arguments.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            calls,
            [("c1", "get", "{\"a\":1}"), ("c2", "put", "{\"b\":2}")]
        );
    }

    #[test]
    fn arguments_as_an_object_never_mix_with_string_pieces() {
        let object_first = decode(concat!(
            "data: {\"id\":\"m\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"c1\",\"index\":0,\"function\":{\"name\":\"get\",\"arguments\":{\"a\":1}}}]}}]}\n\n",
            "data: {\"id\":\"m\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"junk\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ));
        assert!(object_first.contains(&Event::ToolCall {
            call_id: "c1".into(),
            name: "get".into(),
            arguments: "{\"a\":1}".into()
        }));
        let string_first = decode(concat!(
            "data: {\"id\":\"m\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"c1\",\"index\":0,\"function\":{\"name\":\"get\",\"arguments\":\"{\\\"a\\\":\"}}]}}]}\n\n",
            "data: {\"id\":\"m\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":{\"b\":2}}}]}}]}\n\n",
            "data: {\"id\":\"m\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"1}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ));
        assert!(string_first.contains(&Event::ToolCall {
            call_id: "c1".into(),
            name: "get".into(),
            arguments: "{\"a\":1}".into()
        }));
    }

    #[test]
    fn a_responses_request_becomes_a_chat_request() {
        let body = json!({"model": "m", "instructions": "be brief", "max_output_tokens": 50, "temperature": 0.2,
            "reasoning": {"effort": "high"},
            "input": [
                {"role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"type": "function_call", "call_id": "c1", "name": "f", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c1", "output": "42"}],
            "tools": [{"type": "function", "name": "f", "description": "d", "parameters": {"type": "object"}}],
            "tool_choice": {"type": "function", "name": "f"}});
        let chat = to_chat_request(body.as_object().unwrap(), ChatFlavour::default()).unwrap();
        assert_eq!(
            chat["messages"][0],
            json!({"role": "system", "content": "be brief"})
        );
        assert_eq!(
            chat["messages"][1],
            json!({"role": "user", "content": "hi"})
        );
        assert_eq!(
            chat["messages"][2]["tool_calls"][0]["function"]["name"],
            "f"
        );
        assert_eq!(
            chat["messages"][3],
            json!({"role": "tool", "tool_call_id": "c1", "content": "42"})
        );
        assert_eq!(chat["tools"][0]["function"]["name"], "f");
        assert_eq!(chat["tool_choice"]["function"]["name"], "f");
        assert_eq!(
            (chat["max_tokens"].clone(), chat["reasoning_effort"].clone()),
            (json!(50), json!("high"))
        );
        assert_eq!(chat["stream_options"], json!({"include_usage": true}));
        let openrouter = ChatFlavour {
            reasoning: ReasoningParam::ReasoningObject,
            max_tokens: MaxTokensParam::MaxCompletionTokens,
            include_usage: false,
        };
        let chat = to_chat_request(body.as_object().unwrap(), openrouter).unwrap();
        assert_eq!(chat["reasoning"], json!({"effort": "high"}));
        assert_eq!(chat["max_completion_tokens"], 50);
        assert!(chat.get("stream_options").is_none() && chat.get("max_tokens").is_none());
    }

    #[test]
    fn what_chat_completions_cannot_carry_is_refused_by_name() {
        for body in [
            json!({"model": "m", "input": "x", "previous_response_id": "resp_1"}),
            json!({"model": "m", "input": "x", "tools": [{"type": "web_search"}]}),
            json!({"model": "m", "input": [{"type": "computer_call"}]}),
        ] {
            assert!(
                to_chat_request(body.as_object().unwrap(), ChatFlavour::default()).is_err(),
                "{body}"
            );
        }
    }

    #[test]
    fn the_renderer_writes_the_responses_events_and_the_whole_object() {
        let events = decode(concat!(
            "data: {\"id\":\"c9\",\"model\":\"pm\",\"choices\":[{\"delta\":{\"reasoning_content\":\"think\"}}]}\n\n",
            "data: {\"id\":\"c9\",\"choices\":[{\"delta\":{\"content\":\"the answer\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"id\":\"c9\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":4}}\n\n",
            "data: [DONE]\n\n",
        ));
        let mut renderer = ResponsesRenderer::new("catalogue-id");
        let names: Vec<String> = events
            .iter()
            .flat_map(|e| renderer.push(e))
            .map(|(n, _)| n)
            .collect();
        assert_eq!(names.first().map(String::as_str), Some("response.created"));
        assert_eq!(names.last().map(String::as_str), Some("response.completed"));
        assert!(names.contains(&"response.output_text.delta".to_owned()));
        assert!(names.contains(&"response.reasoning_summary_text.delta".to_owned()));
        let response = renderer.response().expect("final");
        // The gateway's own id, not the provider's `c9`; the item ids follow it.
        let id = response["id"].as_str().unwrap();
        assert!(id.starts_with("resp_") && id.len() == 37, "{id}");
        assert!(
            response["output"][0]["id"]
                .as_str()
                .unwrap()
                .starts_with(&format!("rs_{}", &id[5..]))
        );
        assert_ne!(
            ResponsesRenderer::new("m").id,
            ResponsesRenderer::new("m").id
        );
        assert_eq!(response["output"][0]["type"], "reasoning");
        assert_eq!(response["output"][1]["content"][0]["text"], "the answer");
        assert_eq!(response["usage"]["input_tokens"], 10);
        assert!(
            response["usage"].get("output_tokens_details").is_none(),
            "unknown reasoning is absent, not zero"
        );
    }

    #[test]
    fn the_answer_repeats_the_creates_settings_and_the_defaults_and_keeps_the_providers_time() {
        let request = json!({"model": "m", "input": "x", "tools": [{"type": "function", "name": "f"}],
            "tool_choice": "required", "max_output_tokens": 64});
        let mut renderer = ResponsesRenderer::new("m").echoing(request.as_object().unwrap());
        let created = renderer.push(&Event::Created {
            id: Some("chatcmpl-1".into()),
            created: Some(5),
            meta: ResponseMeta::default(),
        });
        let response = &created[0].1["response"];
        assert_eq!(response["created_at"], 5);
        assert_eq!(response["tool_choice"], "required");
        assert_eq!(response["max_output_tokens"], 64);
        assert_eq!(response["tools"][0]["name"], "f");
        assert_eq!(response["text"], json!({"format": {"type": "text"}}));
        assert_eq!(response["truncation"], "disabled");
        assert_eq!(response["temperature"], Value::Null);
        assert!(response["id"].as_str().unwrap().starts_with("resp_"));
        for (name, _) in ECHOED {
            assert!(response.get(name).is_some(), "{name} is missing");
        }
        // No `created` from the provider (Anthropic sends none): the gateway's clock.
        let mut renderer = ResponsesRenderer::new("m");
        let created = renderer.push(&Event::Created {
            id: None,
            created: None,
            meta: ResponseMeta::default(),
        });
        assert!(created[0].1["response"]["created_at"].as_u64().unwrap() > 1_700_000_000);
    }
}

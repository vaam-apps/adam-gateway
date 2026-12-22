//! The legacy Chat Completions front door: `POST {openai}/chat/completions`, for clients that still speak OpenAI's
//! Chat Completions wire. **It is legacy.** The owner's decision of 2026-12-04 is to serve it as soon as possible for
//! legacy clients and to say so everywhere: every answer of the route carries `Deprecation` and a `successor-version`
//! link to the Responses API ([`Legacy`]), the usage event's `operation` is [`OPERATION`] so dashboards show who still
//! uses it, and the docs and the adapter matrix call it legacy. New clients use `POST {openai}/responses`.
//!
//! Like the Anthropic door (`messages.rs`) it adds a translation at the edge and no other path (ADR-0058, "One
//! internal answer stream"): the Chat request becomes a Responses request, the gateway's one internal request, and
//! goes through [`crate::api::forward`] (caller, model, effort, provider, limits, balance, the usage record, the
//! debit). The provider's events ([`Event`]) come back as `chat.completion.chunk` SSE ending with `data: [DONE]`, or
//! folded into one `chat.completion` for a caller that did not stream. Any provider serves it, whatever its own wire.
//!
//! The door is stateless: `previous_response_id`, `conversation`, `background` and `store: true` are refused, and the
//! provider is told `store: false`. Every field it cannot carry is refused with a `400` in OpenAI's error shape and a
//! stable `code` (see [`to_responses_request`]); nothing is dropped without a reason in `docs/chat-completions.md`.
//!
//! OpenAI's facts were read on 2026-12-04 from the API reference (`POST /v1/chat/completions`, the chunk object and
//! `stream_options`) and from the Python SDK's `types/chat` at `main`. `reasoning_content` is not OpenAI's field: it is
//! the name DeepSeek, Qwen and OpenRouter-style providers use for reasoning text, and the one legacy clients read.

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use bytes::Bytes;
use futures_util::{Stream, StreamExt as _};
use serde_json::{Map, Value, json};
use tokio::time::{Instant, sleep_until};

use crate::api::{Answer, Built, Gateway, Tapped, forward};
use crate::catalogue::ModelEntry;
use crate::error::GatewayError;
use crate::event::{Ending, Event};
use crate::messages::{StopScanner, events_of_response};
use crate::provider::ProviderError;
use crate::signed_agents::SignedCall;
use crate::telemetry::Outcome;
use crate::tokens::{ResponseMeta, Usage};
use crate::wire::Wire;

/// The usage event's `operation` for a call through this front door. It says "legacy" on purpose.
pub const OPERATION: &str = "chat_completions_legacy";

/// The `Deprecation` header (RFC 9745): a structured-field date, `@` and Unix seconds, of the owner's decision of
/// 2026-12-04T00:00:00Z.
pub const DEPRECATION: &str = "@1796342400";

/// The most stop sequences a call may name: OpenAI's own limit for this field.
const MAX_STOP_SEQUENCES: usize = 4;
/// The longest stop sequence, in bytes. The gateway's own bound.
const MAX_STOP_LEN: usize = 256;
/// The longest `user`, in bytes. The gateway's own bound.
const MAX_USER_LEN: usize = 256;

/// What marks every answer of the route as legacy: its full path and the successor's.
#[derive(Clone, Debug)]
pub struct Legacy {
    path: String,
    successor: HeaderValue,
}

impl Legacy {
    /// For the route at `path`, whose successor is the Responses route at `successor` (both full paths, with the
    /// service's base path and the surface's prefix as configured).
    #[must_use]
    pub fn new(path: String, successor: &str) -> Self {
        let link = format!("<{successor}>; rel=\"successor-version\"");
        Self {
            path,
            successor: HeaderValue::try_from(link).unwrap_or_else(|_| {
                HeaderValue::from_static("</openai/v1/responses>; rel=\"successor-version\"")
            }),
        }
    }
}

/// The layer that puts `Deprecation` and the `Link` on every answer of the route: a success, a stream, a refusal, a
/// body that is too large, a call the signed-agent path refused. Any other path passes untouched.
pub async fn mark_legacy(
    State(legacy): State<Arc<Legacy>>,
    request: Request,
    next: Next,
) -> Response {
    let on_route = request.uri().path() == legacy.path;
    let mut response = next.run(request).await;
    if on_route {
        let headers = response.headers_mut();
        headers.insert(
            HeaderName::from_static("deprecation"),
            HeaderValue::from_static(DEPRECATION),
        );
        headers.append(header::LINK, legacy.successor.clone());
    }
    response
}

/// What the caller asked of the answer's form. The provider never sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ask {
    /// `stream: true`: `chat.completion.chunk`s, else one `chat.completion`.
    pub stream: bool,
    /// `stream_options.include_usage`: a last chunk with the usage and no choice.
    pub include_usage: bool,
    /// `stop`, applied by the gateway to the answer's text (the Responses API has no `stop`).
    pub stop: Vec<String>,
}

fn refuse(code: &'static str, param: &str, why: &'static str) -> GatewayError {
    let param: String = param
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '[' | ']' | '-') {
                c
            } else {
                '?'
            }
        })
        .take(64)
        .collect();
    GatewayError::ChatRefused { code, param, why }
}

fn unsupported(param: &str, why: &'static str) -> GatewayError {
    refuse("unsupported_parameter", param, why)
}

fn invalid(param: &str, why: &'static str) -> GatewayError {
    refuse("invalid_parameter", param, why)
}

/// The text of a message's content: a string, or a list of text parts.
fn text_parts(content: &Value, param: &str) -> Result<Vec<String>, GatewayError> {
    match content {
        Value::String(text) => Ok(vec![text.clone()]),
        Value::Array(parts) => parts
            .iter()
            .map(|part| match part.get("type").and_then(Value::as_str) {
                Some("text") => Ok(part
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()),
                _ => Err(unsupported(
                    param,
                    "only text content parts are carried here",
                )),
            })
            .collect(),
        _ => Err(invalid(
            param,
            "the content is neither a string nor a list of parts",
        )),
    }
}

fn image(part: &Value, param: &str) -> Result<Value, GatewayError> {
    let image = part
        .get("image_url")
        .ok_or_else(|| invalid(param, "an image part without `image_url`"))?;
    let url = image
        .as_str()
        .or_else(|| image.get("url").and_then(Value::as_str))
        .ok_or_else(|| invalid(param, "an image part without a url"))?;
    let mut out = json!({"type": "input_image", "image_url": url});
    if let Some(detail) = image.get("detail").and_then(Value::as_str) {
        out["detail"] = json!(detail);
    }
    Ok(out)
}

/// The messages as Responses input items, in order: a message for each system, developer, user and assistant text, a
/// `function_call` for each tool call of an assistant message, a `function_call_output` for each `tool` message.
fn input_items(messages: &[Value]) -> Result<Vec<Value>, GatewayError> {
    let mut input = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        let at = format!("messages[{index}]");
        let object = message
            .as_object()
            .ok_or_else(|| invalid(&at, "a message is not an object"))?;
        let role = object.get("role").and_then(Value::as_str).unwrap_or("");
        for key in object.keys() {
            let known = matches!(key.as_str(), "role" | "content" | "name")
                || (role == "assistant"
                    && matches!(key.as_str(), "tool_calls" | "refusal" | "reasoning_content"))
                || (role == "tool" && key == "tool_call_id");
            if !known {
                return Err(refuse(
                    "unknown_parameter",
                    &format!("{at}.{key}"),
                    "a message field this front door does not carry",
                ));
            }
        }
        let content = object.get("content").filter(|c| !c.is_null());
        match role {
            "system" | "developer" => {
                let content = content.ok_or_else(|| invalid(&at, "a message with no content"))?;
                let texts = text_parts(content, &format!("{at}.content"))?;
                let parts: Vec<Value> = texts
                    .iter()
                    .map(|t| json!({"type": "input_text", "text": t}))
                    .collect();
                input.push(json!({"type": "message", "role": role, "content": parts}));
            }
            "user" => {
                let content = content.ok_or_else(|| invalid(&at, "a message with no content"))?;
                let parts = match content {
                    Value::String(text) => vec![json!({"type": "input_text", "text": text})],
                    Value::Array(parts) => {
                        let mut out = Vec::new();
                        for part in parts {
                            match part.get("type").and_then(Value::as_str) {
                                Some("text") => out.push(json!({"type": "input_text",
                                    "text": part.get("text").and_then(Value::as_str).unwrap_or("")})),
                                Some("image_url") => {
                                    out.push(image(part, &format!("{at}.content"))?);
                                }
                                _ => {
                                    return Err(unsupported(
                                        &format!("{at}.content"),
                                        "a user content part other than text and image_url (audio and files are not carried)",
                                    ));
                                }
                            }
                        }
                        out
                    }
                    _ => {
                        return Err(invalid(
                            &format!("{at}.content"),
                            "the content is neither a string nor a list of parts",
                        ));
                    }
                };
                input.push(json!({"type": "message", "role": "user", "content": parts}));
            }
            "assistant" => {
                let calls = object.get("tool_calls").filter(|c| !c.is_null());
                if content.is_none() && calls.is_none() {
                    return Err(invalid(
                        &at,
                        "an assistant message with neither content nor tool_calls",
                    ));
                }
                if let Some(content) = content {
                    let parts: Vec<Value> = match content {
                        Value::String(text) => vec![json!({"type": "output_text", "text": text})],
                        Value::Array(parts) => parts
                            .iter()
                            .map(|part| match part.get("type").and_then(Value::as_str) {
                                Some("text") => Ok(json!({"type": "output_text",
                                    "text": part.get("text").and_then(Value::as_str).unwrap_or("")})),
                                // A refusal the model made earlier is history: it is replayed as its text.
                                Some("refusal") => Ok(json!({"type": "output_text",
                                    "text": part.get("refusal").and_then(Value::as_str).unwrap_or("")})),
                                _ => Err(unsupported(
                                    &format!("{at}.content"),
                                    "an assistant content part other than text and refusal",
                                )),
                            })
                            .collect::<Result<_, _>>()?,
                        _ => {
                            return Err(invalid(
                                &format!("{at}.content"),
                                "the content is neither a string nor a list of parts",
                            ));
                        }
                    };
                    if !parts.is_empty() {
                        input.push(
                            json!({"type": "message", "role": "assistant", "content": parts}),
                        );
                    }
                }
                for call in calls
                    .map(|c| c.as_array())
                    .unwrap_or(Some(&Vec::new()))
                    .ok_or_else(|| {
                        invalid(&format!("{at}.tool_calls"), "`tool_calls` is not a list")
                    })?
                {
                    let here = format!("{at}.tool_calls");
                    if call.get("type").and_then(Value::as_str) != Some("function") {
                        return Err(unsupported(
                            &here,
                            "a tool call that is not a function call",
                        ));
                    }
                    let id = call
                        .get("id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| invalid(&here, "a tool call without an id"))?;
                    let function = call.get("function").unwrap_or(&Value::Null);
                    let name = function
                        .get("name")
                        .and_then(Value::as_str)
                        .ok_or_else(|| invalid(&here, "a tool call without a function name"))?;
                    let arguments = function
                        .get("arguments")
                        .and_then(Value::as_str)
                        .unwrap_or("{}");
                    input.push(json!({"type": "function_call", "call_id": id, "name": name, "arguments": arguments}));
                }
            }
            "tool" => {
                let id = object
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid(&at, "a tool message without `tool_call_id`"))?;
                let content = content.ok_or_else(|| invalid(&at, "a message with no content"))?;
                let output = text_parts(content, &format!("{at}.content"))?.join("\n");
                input
                    .push(json!({"type": "function_call_output", "call_id": id, "output": output}));
            }
            "function" => {
                return Err(unsupported(
                    &format!("{at}.role"),
                    "the deprecated `function` role (use `tool`)",
                ));
            }
            _ => {
                return Err(invalid(
                    &format!("{at}.role"),
                    "a message with no usable role",
                ));
            }
        }
    }
    Ok(input)
}

fn count(body: &Map<String, Value>, key: &str) -> Result<Option<u64>, GatewayError> {
    match body.get(key).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(value) => match value.as_u64() {
            Some(n) if n > 0 => Ok(Some(n)),
            _ => Err(invalid(key, "not a whole number above 0")),
        },
    }
}

/// A Chat Completions request as a Responses request, and what the caller asked of the answer's form.
///
/// Each field is mapped, ignored for a stated reason, or refused (`docs/chat-completions.md`). The refusal codes are
/// `unknown_parameter` (a field of no Chat Completions request this gateway knows), `unsupported_parameter` (a field
/// it knows and does not carry), `server_state_unsupported` (`previous_response_id`, `conversation`, `background`,
/// `store: true`: the door is stateless) and `invalid_parameter` (a value of the wrong kind).
///
/// # Errors
/// [`GatewayError::ChatRefused`], or [`GatewayError::InvalidRequest`] for a body that is not a JSON object.
#[allow(clippy::too_many_lines)]
pub fn to_responses_request(body: &Value) -> Result<(Value, Ask), GatewayError> {
    let body = body.as_object().ok_or(GatewayError::InvalidRequest(
        "the body is not a JSON object",
    ))?;
    for (key, value) in body {
        let null = value.is_null();
        match key.as_str() {
            "model"
            | "messages"
            | "stream"
            | "stream_options"
            | "max_tokens"
            | "max_completion_tokens"
            | "temperature"
            | "top_p"
            | "stop"
            | "tools"
            | "tool_choice"
            | "parallel_tool_calls"
            | "response_format"
            | "reasoning_effort"
            | "user" => {}
            // Ignored: a hint or a label that changes no answer. Reasons in docs/chat-completions.md.
            "metadata"
            | "seed"
            | "prompt_cache_key"
            | "prompt_cache_retention"
            | "safety_identifier" => {}
            "n" if null || *value == json!(1) => {}
            "n" => return Err(unsupported("n", "only one choice (`n: 1`) is served")),
            "store" if null || *value == json!(false) => {}
            "store" => {
                return Err(refuse(
                    "server_state_unsupported",
                    "store",
                    "this front door is stateless and keeps no completion",
                ));
            }
            "previous_response_id" | "conversation" | "background"
                if null || *value == json!(false) => {}
            "previous_response_id" | "conversation" | "background" => {
                return Err(refuse(
                    "server_state_unsupported",
                    key,
                    "this front door is stateless: the caller holds the conversation",
                ));
            }
            // Neutral values mean "as if absent"; any other value changes the answer and is refused.
            "frequency_penalty" | "presence_penalty" if null || value.as_f64() == Some(0.0) => {}
            "logit_bias" if null || value.as_object().is_some_and(Map::is_empty) => {}
            "logprobs" if null || *value == json!(false) => {}
            "modalities" if null || *value == json!(["text"]) => {}
            "service_tier" if null || *value == json!("auto") || *value == json!("default") => {}
            "functions" | "function_call" | "top_logprobs" | "audio" | "prediction"
            | "web_search_options" | "verbosity"
                if null => {}
            "frequency_penalty" | "presence_penalty" | "logit_bias" | "logprobs"
            | "top_logprobs" | "modalities" | "service_tier" | "audio" | "prediction"
            | "web_search_options" | "verbosity" => {
                return Err(unsupported(
                    key,
                    "the Responses API behind this door has no such control",
                ));
            }
            "functions" | "function_call" => {
                return Err(unsupported(
                    key,
                    "the deprecated function-calling fields (use `tools` and `tool_choice`)",
                ));
            }
            _ => {
                return Err(refuse(
                    "unknown_parameter",
                    key,
                    "a field of no request this front door knows",
                ));
            }
        }
    }

    let model = body
        .get("model")
        .and_then(Value::as_str)
        .ok_or(GatewayError::InvalidRequest("`model` is missing"))?;
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .filter(|m| !m.is_empty())
        .ok_or_else(|| invalid("messages", "`messages` is missing or empty"))?;
    let stream = match body.get("stream") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(stream)) => *stream,
        Some(_) => return Err(invalid("stream", "not a boolean")),
    };

    let mut out = Map::new();
    out.insert("model".into(), json!(model));
    out.insert("input".into(), Value::Array(input_items(messages)?));
    out.insert("stream".into(), json!(true));
    // A Chat Completions caller holds its own conversation: nothing is kept anywhere.
    out.insert("store".into(), json!(false));

    let mut include_usage = false;
    if let Some(options) = body.get("stream_options").filter(|o| !o.is_null()) {
        let options = options
            .as_object()
            .ok_or_else(|| invalid("stream_options", "not an object"))?;
        if !stream {
            return Err(invalid(
                "stream_options",
                "`stream_options` is only for a streamed call",
            ));
        }
        for (key, value) in options {
            match key.as_str() {
                "include_usage" => {
                    include_usage = value
                        .as_bool()
                        .ok_or_else(|| invalid("stream_options.include_usage", "not a boolean"))?;
                }
                // Obfuscation pads chunks against side channels; the gateway's stream has none to hide.
                "include_obfuscation" => {}
                other => {
                    return Err(refuse(
                        "unknown_parameter",
                        &format!("stream_options.{other}"),
                        "an option this front door does not know",
                    ));
                }
            }
        }
    }

    let limit = count(body, "max_completion_tokens")?;
    let legacy_limit = count(body, "max_tokens")?;
    if let (Some(a), Some(b)) = (limit, legacy_limit)
        && a != b
    {
        return Err(invalid(
            "max_tokens",
            "`max_tokens` and `max_completion_tokens` name different limits",
        ));
    }
    if let Some(limit) = limit.or(legacy_limit) {
        out.insert("max_output_tokens".into(), json!(limit));
    }
    for key in ["temperature", "top_p"] {
        if let Some(value) = body.get(key).filter(|v| !v.is_null()) {
            if !value.is_number() {
                return Err(invalid(key, "not a number"));
            }
            out.insert(key.into(), value.clone());
        }
    }
    if let Some(value) = body.get("parallel_tool_calls").filter(|v| !v.is_null()) {
        if !value.is_boolean() {
            return Err(invalid("parallel_tool_calls", "not a boolean"));
        }
        out.insert("parallel_tool_calls".into(), value.clone());
    }
    if let Some(user) = body.get("user").filter(|v| !v.is_null()) {
        match user.as_str() {
            Some(user) if user.len() <= MAX_USER_LEN => {
                out.insert("user".into(), json!(user));
            }
            _ => return Err(invalid("user", "not a string of at most 256 bytes")),
        }
    }
    if let Some(effort) = body.get("reasoning_effort").filter(|v| !v.is_null()) {
        let effort = effort
            .as_str()
            .ok_or_else(|| invalid("reasoning_effort", "not a string"))?;
        let mut reasoning = json!({"effort": effort});
        // Reasoning text only comes back when it is asked for; `none` asks for no reasoning.
        if effort != "none" {
            reasoning["summary"] = json!("auto");
        }
        out.insert("reasoning".into(), reasoning);
    }

    let mut stop = Vec::new();
    match body.get("stop").filter(|s| !s.is_null()) {
        None => {}
        Some(Value::String(one)) => stop.push(one.clone()),
        Some(Value::Array(many)) => {
            for one in many {
                stop.push(
                    one.as_str()
                        .ok_or_else(|| invalid("stop", "not a string or a list of strings"))?
                        .to_owned(),
                );
            }
        }
        Some(_) => return Err(invalid("stop", "not a string or a list of strings")),
    }
    if stop.len() > MAX_STOP_SEQUENCES {
        return Err(invalid("stop", "more than 4 stop sequences"));
    }
    if stop.iter().any(|s| s.is_empty() || s.len() > MAX_STOP_LEN) {
        return Err(invalid(
            "stop",
            "a stop sequence that is empty or longer than 256 bytes",
        ));
    }

    if let Some(tools) = body.get("tools").filter(|t| !t.is_null()) {
        let mut converted = Vec::new();
        for tool in tools
            .as_array()
            .ok_or_else(|| invalid("tools", "not a list"))?
        {
            if tool.get("type").and_then(Value::as_str) != Some("function") {
                return Err(unsupported("tools", "only function tools are carried"));
            }
            let function = tool
                .get("function")
                .and_then(Value::as_object)
                .ok_or_else(|| invalid("tools", "a function tool without `function`"))?;
            let name = function
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("tools", "a function tool without a name"))?;
            let mut mapped = json!({
                "type": "function",
                "name": name,
                "parameters": function.get("parameters").cloned().unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                // Responses' `strict` defaults to true; Chat Completions' is off unless asked.
                "strict": function.get("strict").and_then(Value::as_bool).unwrap_or(false),
            });
            if let Some(description) = function.get("description").and_then(Value::as_str) {
                mapped["description"] = json!(description);
            }
            converted.push(mapped);
        }
        if !converted.is_empty() {
            out.insert("tools".into(), Value::Array(converted));
        }
    }
    if let Some(choice) = body.get("tool_choice").filter(|c| !c.is_null()) {
        let mapped = match choice {
            Value::String(word) if matches!(word.as_str(), "none" | "auto" | "required") => {
                choice.clone()
            }
            Value::Object(_) if choice.get("type").and_then(Value::as_str) == Some("function") => {
                let name = choice
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid("tool_choice", "a function choice without a name"))?;
                json!({"type": "function", "name": name})
            }
            _ => {
                return Err(unsupported(
                    "tool_choice",
                    "only `none`, `auto`, `required` and a named function are carried",
                ));
            }
        };
        out.insert("tool_choice".into(), mapped);
    }
    if let Some(format) = body.get("response_format").filter(|f| !f.is_null()) {
        match format.get("type").and_then(Value::as_str) {
            Some("text") => {}
            Some("json_object") => {
                out.insert("text".into(), json!({"format": {"type": "json_object"}}));
            }
            Some("json_schema") => {
                let schema = format
                    .get("json_schema")
                    .and_then(Value::as_object)
                    .ok_or_else(|| invalid("response_format", "`json_schema` is missing"))?;
                let mut mapped = json!({"type": "json_schema"});
                for key in ["name", "schema", "strict", "description"] {
                    if let Some(value) = schema.get(key) {
                        mapped[key] = value.clone();
                    }
                }
                out.insert("text".into(), json!({"format": mapped}));
            }
            _ => {
                return Err(unsupported(
                    "response_format",
                    "a response format this front door does not know",
                ));
            }
        }
    }

    Ok((
        Value::Object(out),
        Ask {
            stream,
            include_usage,
            stop,
        },
    ))
}

/// Chat Completions' `usage` from the gateway's counts.
#[must_use]
pub fn usage_json(usage: Option<Usage>) -> Value {
    let usage = usage.unwrap_or_default();
    let mut value = json!({
        "prompt_tokens": usage.input_tokens,
        "completion_tokens": usage.output_tokens,
        "total_tokens": usage.total_tokens,
        "prompt_tokens_details": {"cached_tokens": usage.cached_tokens},
    });
    if let Some(reasoning) = usage.reasoning_tokens {
        value["completion_tokens_details"] = json!({"reasoning_tokens": reasoning});
    }
    value
}

fn error_chunk(kind: &str, code: &str, message: &str) -> Value {
    json!({"error": {"message": message, "type": kind, "param": null, "code": code}})
}

/// Turns the gateway's events into `chat.completion.chunk`s: one with the role, then the text, reasoning and tool
/// call deltas, then one with the `finish_reason`, then (when asked) one with the usage and no choice; or an `error`
/// object, after which nothing follows.
pub struct Assembler {
    id: String,
    model: String,
    created: u64,
    usage: bool,
    stops: StopScanner,
    next_call: u64,
    tool_used: bool,
    stopped: bool,
    ended: bool,
    complete: bool,
}

impl Assembler {
    /// An answer to a caller that asked `ask`, named `model` (the catalogue id). A call that did not stream always
    /// gets its usage.
    #[must_use]
    pub fn new(ask: &Ask, model: String) -> Self {
        let created = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        Self {
            id: format!("chatcmpl-{}", uuid::Uuid::new_v4().simple()),
            model,
            created,
            usage: ask.include_usage || !ask.stream,
            stops: StopScanner::new(ask.stop.clone()),
            next_call: 0,
            tool_used: false,
            stopped: false,
            ended: false,
            complete: false,
        }
    }

    /// Whether the answer is over (the last chunk or an error went out).
    #[must_use]
    pub fn is_ended(&self) -> bool {
        self.ended
    }

    /// Whether the answer ended well: the stream then closes with `data: [DONE]`.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.complete
    }

    fn chunk(&self, delta: &Value, finish: Option<&str>) -> Value {
        let mut chunk = json!({
            "id": self.id, "object": "chat.completion.chunk", "created": self.created, "model": self.model,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        });
        if self.usage {
            chunk["usage"] = Value::Null;
        }
        chunk
    }

    /// The first chunk: the assistant's role.
    pub fn start(&self, out: &mut Vec<Value>) {
        out.push(self.chunk(&json!({"role": "assistant", "content": ""}), None));
    }

    /// End the answer with an `error` object.
    pub fn fail(&mut self, kind: &str, code: &str, message: &str, out: &mut Vec<Value>) {
        if self.ended {
            return;
        }
        self.ended = true;
        out.push(error_chunk(kind, code, message));
    }

    /// The provider's stream failed.
    pub fn fail_provider(&mut self, error: ProviderError, out: &mut Vec<Value>) {
        let gateway = GatewayError::Upstream(error);
        let body = gateway.openai_body();
        let e = &body["error"];
        self.fail(
            e["type"].as_str().unwrap_or("upstream_error"),
            e["code"].as_str().unwrap_or("provider_unavailable"),
            e["message"]
                .as_str()
                .unwrap_or("The model provider failed."),
            out,
        );
    }

    fn text(&self, text: String, out: &mut Vec<Value>) {
        if !text.is_empty() {
            out.push(self.chunk(&json!({"content": text}), None));
        }
    }

    /// One of the provider's events.
    pub fn on_event(&mut self, event: Event, out: &mut Vec<Value>) {
        if self.ended {
            return;
        }
        match event {
            Event::Text(piece) => {
                if self.stopped {
                    return;
                }
                let (sent, reached) = self.stops.push(&piece);
                self.text(sent, out);
                self.stopped = reached.is_some();
            }
            Event::Reasoning(piece) => {
                if self.stopped || piece.is_empty() {
                    return;
                }
                out.push(self.chunk(&json!({"reasoning_content": piece}), None));
            }
            Event::ToolCall {
                call_id,
                name,
                arguments,
            } => {
                if self.stopped {
                    return;
                }
                let rest = self.stops.flush();
                self.text(rest, out);
                let index = self.next_call;
                self.next_call += 1;
                self.tool_used = true;
                // The gateway's events carry a tool call whole: it goes as one delta.
                out.push(self.chunk(
                    &json!({"tool_calls": [{"index": index, "id": call_id, "type": "function",
                        "function": {"name": name, "arguments": arguments}}]}),
                    None,
                ));
            }
            Event::Done { ending, meta } => {
                if !self.stopped {
                    let rest = self.stops.flush();
                    self.text(rest, out);
                }
                let reason = self.finish_reason(ending, &meta);
                out.push(self.chunk(&json!({}), Some(reason)));
                if self.usage {
                    let mut usage = usage_json(meta.usage);
                    crate::billing_id::insert(&mut usage, meta.billing_id.as_deref());
                    out.push(json!({
                        "id": self.id, "object": "chat.completion.chunk", "created": self.created,
                        "model": self.model, "choices": [], "usage": usage,
                    }));
                }
                self.ended = true;
                self.complete = true;
            }
            Event::Failed { .. } => self.fail(
                "upstream_error",
                "provider_failed",
                "The model provider failed the call.",
                out,
            ),
            Event::Malformed => self.fail(
                "upstream_error",
                "provider_answer_unreadable",
                "The gateway could not read the provider's answer.",
                out,
            ),
            Event::Created { .. } | Event::Progress { .. } | Event::Held { .. } | Event::Other => {}
        }
    }

    fn finish_reason(&self, ending: Ending, meta: &ResponseMeta) -> &'static str {
        if self.stopped {
            return "stop";
        }
        match ending {
            Ending::Completed if self.tool_used => "tool_calls",
            Ending::Completed => "stop",
            Ending::Length => "length",
            Ending::Incomplete if meta.finish_reasons.iter().any(|r| r == "content_filter") => {
                "content_filter"
            }
            Ending::Incomplete => "stop",
        }
    }
}

/// The chunks folded into one `chat.completion`, as an SDK accumulates them. An `error` object is the error.
///
/// # Errors
/// The `error` object of a failed answer.
pub fn accumulate(chunks: &[Value]) -> Result<Value, Value> {
    let mut completion = json!({"object": "chat.completion", "choices": [{"index": 0, "finish_reason": null, "logprobs": null}]});
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut calls: BTreeMap<u64, Value> = BTreeMap::new();
    for chunk in chunks {
        if let Some(error) = chunk.get("error") {
            return Err(error.clone());
        }
        for key in ["id", "created", "model"] {
            completion[key] = chunk[key].clone();
        }
        if chunk.get("usage").is_some_and(|u| !u.is_null()) {
            completion["usage"] = chunk["usage"].clone();
        }
        let Some(choice) = chunk["choices"].get(0) else {
            continue;
        };
        let delta = &choice["delta"];
        content.push_str(delta["content"].as_str().unwrap_or(""));
        reasoning.push_str(delta["reasoning_content"].as_str().unwrap_or(""));
        for call in delta["tool_calls"].as_array().into_iter().flatten() {
            let index = call["index"].as_u64().unwrap_or(0);
            let entry = calls.entry(index).or_insert_with(|| {
                json!({"id": call["id"], "type": "function", "function": {"name": call["function"]["name"], "arguments": ""}})
            });
            let mut arguments = entry["function"]["arguments"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            arguments.push_str(call["function"]["arguments"].as_str().unwrap_or(""));
            entry["function"]["arguments"] = json!(arguments);
        }
        if let Some(reason) = choice["finish_reason"].as_str() {
            completion["choices"][0]["finish_reason"] = json!(reason);
        }
    }
    let mut message = json!({"role": "assistant", "refusal": null});
    message["content"] = if content.is_empty() && !calls.is_empty() {
        Value::Null
    } else {
        json!(content)
    };
    if !reasoning.is_empty() {
        message["reasoning_content"] = json!(reasoning);
    }
    if !calls.is_empty() {
        message["tool_calls"] = Value::Array(calls.into_values().collect());
    }
    completion["choices"][0]["message"] = message;
    Ok(completion)
}

fn sse(chunks: &[Value], done: bool) -> Bytes {
    let mut out = String::new();
    for chunk in chunks {
        out.push_str("data: ");
        out.push_str(&chunk.to_string());
        out.push_str("\n\n");
    }
    if done {
        out.push_str("data: [DONE]\n\n");
    }
    Bytes::from(out)
}

/// The answer's stream as SSE. A comment line goes after 15 s of silence, as the compact stream's keep-alive. The
/// provider's stream is read to its end even after the last chunk or a stop sequence, so the call is metered from the
/// provider's own count.
fn stream_body(
    chunks: Box<Tapped>,
    mut assembler: Assembler,
) -> impl Stream<Item = Result<Bytes, io::Error>> + Send {
    let mut chunks = chunks;
    async_stream::stream! {
        let mut out = Vec::new();
        assembler.start(&mut out);
        yield Ok(sse(&out, false));
        let mut last_write = Instant::now();
        let mut closed = false;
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
                        // A stream that ends with neither a last chunk nor an error was cut.
                        assembler.fail("upstream_error", "provider_unavailable", "The provider closed the answer early.", &mut out);
                        ended = true;
                    }
                },
                () = sleep_until(keep_alive), if !assembler.is_ended() => {
                    yield Ok(Bytes::from_static(b": keep-alive\n\n"));
                    last_write = Instant::now();
                }
            }
            let done = assembler.is_complete() && !closed;
            if !out.is_empty() || done {
                last_write = Instant::now();
                closed |= done;
                yield Ok(sse(&out, done));
            }
            if ended {
                break;
            }
        }
    }
}

/// The status of an answer that failed after the provider accepted it, for a caller that did not stream.
fn failure_status(error: &Value) -> StatusCode {
    match error.get("code").and_then(Value::as_str) {
        Some("provider_timeout") => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::BAD_GATEWAY,
    }
}

fn whole(chunks: &[Value]) -> Response {
    match accumulate(chunks) {
        Ok(completion) => (StatusCode::OK, Json(completion)).into_response(),
        Err(error) => (failure_status(&error), Json(json!({"error": error}))).into_response(),
    }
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

fn provider_failed() -> Response {
    let body = error_chunk(
        "upstream_error",
        "provider_unavailable",
        "The model provider failed the call.",
    );
    (StatusCode::BAD_GATEWAY, Json(body)).into_response()
}

async fn render(answer: Answer, entry: &ModelEntry, ask: &Ask) -> Response {
    let mut assembler = Assembler::new(ask, entry.id.clone());
    match answer {
        // A provider's own refusal: its status and its OpenAI-shaped body, as they came.
        Answer::Full {
            status,
            content_type,
            body,
            ..
        } if !status.is_success() => {
            let mut response = Response::new(Body::from(body));
            *response.status_mut() = status;
            if let Some(ct) = content_type.and_then(|ct| HeaderValue::from_str(&ct).ok()) {
                response.headers_mut().insert(header::CONTENT_TYPE, ct);
            }
            response
        }
        Answer::Full {
            body, billing_id, ..
        } => {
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
                    "upstream_error",
                    "provider_unavailable",
                    "The provider closed the answer early.",
                    &mut out,
                );
            }
            if ask.stream {
                sse_response(Body::from(sse(&out, assembler.is_complete())))
            } else {
                whole(&out)
            }
        }
        Answer::Stream { status, chunks, .. } if !status.is_success() => {
            drop(chunks);
            provider_failed_with(status)
        }
        Answer::Stream { chunks, .. } if ask.stream => {
            sse_response(Body::from_stream(stream_body(chunks, assembler)))
        }
        Answer::Stream { chunks, .. } => collect(chunks, assembler).await,
    }
}

fn provider_failed_with(status: StatusCode) -> Response {
    let mut response = provider_failed();
    *response.status_mut() = status;
    response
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
            "upstream_error",
            "provider_unavailable",
            "The provider closed the answer early.",
            &mut out,
        );
    }
    // The stream ended: dropping it writes the usage event.
    drop(chunks);
    whole(&out)
}

/// `POST {openai}/chat/completions`. **Legacy**: the answer is marked by [`mark_legacy`].
pub(crate) async fn chat_completions(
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
            let (request, asked) = to_responses_request(&value)?;
            ask = asked;
            // `prompt_cache_key` is not carried upstream, but it routes the call (ADR-AG-0006).
            let cache_key = value
                .get("prompt_cache_key")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Ok(Built { request, cache_key })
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
            error.into_response()
        }
    }
}

//! The Gemini native wire, toward a provider (ADR-0058, amended 2026-12-02): a Responses request becomes a
//! `streamGenerateContent` request, and the `GenerateContentResponse` chunks become the gateway's [`Event`]s.
//! The Responses answer is rendered from the events by `chat.rs`'s renderer, as for every adapter.
//!
//! Why native, not Gemini's OpenAI-compatible endpoint: that endpoint is in beta and documents neither the
//! thought-signature format nor reasoning and cached counts in usage (read 2026-12-02, see ADR-0058). A
//! signature is needed to continue a tool call on Gemini 3 and later (a missing one is a `400`), and the
//! gateway holds no state, so **the signature rides in the tool call's `call_id`**: `"{id}~{signature}"`.
//! A client that replays its history sends the `call_id` back, and the gateway reads the signature out of it.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::chat::Unsupported;
use crate::event::{Ending, Event, WireDecoder};
use crate::tokens::{ResponseMeta, Usage};

/// Whether to send a thinking level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GeminiThinking {
    /// `includeThoughts: true` when the call asks for an effort, and no level.
    #[default]
    Default,
    /// Also `thinkingLevel` (`low`, `medium`, `high`). Gemini 3 recommends it and Gemini 4 requires it; the
    /// value's exact spelling is *unverified*.
    Level,
}

/// What differs per Gemini provider.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GeminiSettings {
    /// Whether to send a thinking level.
    pub thinking: GeminiThinking,
}

/// The `call_id` of a tool call: Gemini's id (or the one the gateway made) and its thought signature.
#[must_use]
pub fn encode_call_id(id: &str, signature: Option<&str>) -> String {
    signature.map_or_else(|| id.to_owned(), |sig| format!("{id}~{sig}"))
}

fn decode_call_id(call_id: &str) -> (&str, Option<&str>) {
    match call_id.split_once('~') {
        Some((id, sig)) => (id, Some(sig)),
        None => (call_id, None),
    }
}

fn parts(role: &str, content: &Value) -> Result<Vec<Value>, Unsupported> {
    match content {
        Value::String(text) => Ok(vec![json!({"text": text})]),
        Value::Array(items) => {
            let mut out = Vec::new();
            for part in items {
                match part.get("type").and_then(Value::as_str) {
                    Some("input_text" | "output_text" | "text") => {
                        out.push(
                            json!({"text": part.get("text").and_then(Value::as_str).unwrap_or("")}),
                        );
                    }
                    Some("input_image") if role == "user" => {
                        let url = part.get("image_url").and_then(Value::as_str).unwrap_or("");
                        let (media, data) = url
                            .strip_prefix("data:")
                            .and_then(|rest| rest.split_once(";base64,"))
                            .ok_or("an image that is not a base64 data URL (Gemini needs the media type)")?;
                        out.push(json!({"inlineData": {"mimeType": media, "data": data}}));
                    }
                    _ => return Err("an input content part this provider's wire cannot carry"),
                }
            }
            Ok(out)
        }
        _ => Err("a message with no content"),
    }
}

fn push_turn(contents: &mut Vec<Value>, role: &str, mut new: Vec<Value>) {
    if let Some(last) = contents.last_mut()
        && last["role"] == role
        && let Some(existing) = last.get_mut("parts").and_then(Value::as_array_mut)
    {
        existing.append(&mut new);
    } else {
        contents.push(json!({"role": role, "parts": new}));
    }
}

/// A Responses request as a `streamGenerateContent` body. The model is in the URL, not here.
///
/// # Errors
/// [`Unsupported`] for what Gemini's wire has no place for here: server-held state, hosted tools, structured
/// output, an image that is not inline.
pub fn to_gemini_request(
    body: &Map<String, Value>,
    settings: GeminiSettings,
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
        return Err("a structured-output format (not mapped for Gemini yet)");
    }
    let mut system: Vec<String> = Vec::new();
    if let Some(text) = body.get("instructions").and_then(Value::as_str) {
        system.push(text.to_owned());
    }
    let mut contents: Vec<Value> = Vec::new();
    // A `function_call_output` has only the call's id; Gemini's `functionResponse` needs its name.
    let mut names: BTreeMap<String, String> = BTreeMap::new();
    match body.get("input") {
        Some(Value::String(text)) => push_turn(&mut contents, "user", vec![json!({"text": text})]),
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
                                for part in parts("system", content)? {
                                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                                        system.push(text.to_owned());
                                    }
                                }
                            }
                            "user" => push_turn(&mut contents, "user", parts(role, content)?),
                            "assistant" => push_turn(&mut contents, "model", parts(role, content)?),
                            _ => return Err("a message with no usable role"),
                        }
                    }
                    "function_call" => {
                        let call_id = item
                            .get("call_id")
                            .and_then(Value::as_str)
                            .ok_or("a function_call with no call_id")?;
                        let name = item
                            .get("name")
                            .and_then(Value::as_str)
                            .ok_or("a function_call with no name")?;
                        let args: Value = serde_json::from_str(
                            item.get("arguments")
                                .and_then(Value::as_str)
                                .unwrap_or("{}"),
                        )
                        .ok()
                        .filter(Value::is_object)
                        .ok_or("a function_call whose arguments are not a JSON object")?;
                        let (id, signature) = decode_call_id(call_id);
                        names.insert(call_id.to_owned(), name.to_owned());
                        let mut part =
                            json!({"functionCall": {"name": name, "id": id, "args": args}});
                        if let Some(signature) = signature {
                            part["thoughtSignature"] = json!(signature);
                        }
                        push_turn(&mut contents, "model", vec![part]);
                    }
                    "function_call_output" => {
                        let call_id = item
                            .get("call_id")
                            .and_then(Value::as_str)
                            .ok_or("a function_call_output with no call_id")?;
                        let name = names.get(call_id).ok_or("a function_call_output whose call is not in the input (Gemini needs the function's name)")?;
                        let output = match item.get("output") {
                            Some(Value::String(text)) => serde_json::from_str::<Value>(text)
                                .ok()
                                .filter(Value::is_object)
                                .unwrap_or_else(|| json!({"result": text})),
                            Some(other) => json!({"result": other}),
                            None => json!({"result": ""}),
                        };
                        let (id, _) = decode_call_id(call_id);
                        push_turn(
                            &mut contents,
                            "user",
                            vec![
                                json!({"functionResponse": {"name": name, "id": id, "response": output}}),
                            ],
                        );
                    }
                    "reasoning" => {}
                    _ => return Err("an input item this provider's wire cannot carry"),
                }
            }
        }
        _ => return Err("`input` is missing"),
    }

    let mut out = Map::new();
    out.insert("contents".into(), Value::Array(contents));
    if !system.is_empty() {
        out.insert(
            "systemInstruction".into(),
            json!({"parts": [{"text": system.join("\n\n")}]}),
        );
    }
    let mut generation = Map::new();
    if let Some(limit) = body.get("max_output_tokens").filter(|v| v.is_u64()) {
        generation.insert("maxOutputTokens".into(), limit.clone());
    }
    for (from, to) in [("temperature", "temperature"), ("top_p", "topP")] {
        if let Some(value) = body.get(from).filter(|v| !v.is_null()) {
            generation.insert(to.into(), value.clone());
        }
    }
    if let Some(effort) = body
        .get("reasoning")
        .and_then(|r| r.get("effort"))
        .and_then(Value::as_str)
    {
        let level = match effort {
            "minimal" | "low" => Some("low"),
            "medium" => Some("medium"),
            "high" | "xhigh" | "max" => Some("high"),
            _ => None,
        };
        if let Some(level) = level {
            let mut thinking = Map::new();
            thinking.insert("includeThoughts".into(), json!(true));
            if settings.thinking == GeminiThinking::Level {
                thinking.insert("thinkingLevel".into(), json!(level));
            }
            generation.insert("thinkingConfig".into(), Value::Object(thinking));
        }
    }
    if !generation.is_empty() {
        out.insert("generationConfig".into(), Value::Object(generation));
    }
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        let mut declarations = Vec::new();
        for tool in tools {
            if tool.get("type").and_then(Value::as_str) != Some("function") {
                return Err("a hosted tool (only function tools cross to Gemini)");
            }
            let name = tool
                .get("name")
                .and_then(Value::as_str)
                .ok_or("a function tool with no name")?;
            let mut declaration = Map::new();
            declaration.insert("name".into(), json!(name));
            if let Some(description) = tool.get("description") {
                declaration.insert("description".into(), description.clone());
            }
            // `parameters` is an OpenAPI 3.0 Schema subset; `parametersJsonSchema` takes JSON Schema, which is
            // what a Responses tool carries (the two are mutually exclusive; quoted in ADR-0058).
            if let Some(parameters) = tool.get("parameters") {
                declaration.insert("parametersJsonSchema".into(), parameters.clone());
            }
            declarations.push(Value::Object(declaration));
        }
        if !declarations.is_empty() {
            out.insert(
                "tools".into(),
                json!([{"functionDeclarations": declarations}]),
            );
        }
    }
    match body.get("tool_choice") {
        Some(Value::String(choice)) => {
            let mode = match choice.as_str() {
                "auto" => "AUTO",
                "required" => "ANY",
                "none" => "NONE",
                _ => return Err("a tool_choice this provider's wire cannot carry"),
            };
            out.insert(
                "toolConfig".into(),
                json!({"functionCallingConfig": {"mode": mode}}),
            );
        }
        Some(Value::Object(choice))
            if choice.get("type").and_then(Value::as_str) == Some("function") =>
        {
            let name = choice
                .get("name")
                .and_then(Value::as_str)
                .ok_or("a tool_choice with no function name")?;
            out.insert(
                "toolConfig".into(),
                json!({"functionCallingConfig": {"mode": "ANY", "allowedFunctionNames": [name]}}),
            );
        }
        Some(Value::Null) | None => {}
        Some(_) => return Err("a tool_choice this provider's wire cannot carry"),
    }
    Ok(Value::Object(out))
}

/// A Gemini error body (`{"error":{"code","message","status"}}`) as OpenAI's shape.
#[must_use]
pub fn error_to_openai(body: &[u8]) -> Option<Value> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let error = value.get("error")?;
    let kind = error
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN");
    Some(json!({"error": {
        "message": error.get("message").and_then(Value::as_str).unwrap_or("The provider failed the call."),
        "type": kind, "param": null, "code": kind}}))
}

fn number(value: &Value, key: &str) -> Option<u64> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .filter(|n| *n <= 10_000_000)
}

/// Reads `GenerateContentResponse` chunks into [`Event`]s.
#[derive(Default)]
pub struct GeminiDecoder {
    started: bool,
    id: Option<String>,
    model: Option<String>,
    usage: Option<Value>,
    finish: Option<String>,
    blocked: bool,
    calls: u64,
    tool_calls: bool,
    done: bool,
}

impl GeminiDecoder {
    /// A decoder that has seen nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn usage(&self) -> Option<Usage> {
        let meta = self.usage.as_ref()?;
        let thoughts = number(meta, "thoughtsTokenCount");
        // Billing is the candidates plus the thinking; `totalTokenCount` includes both apart (*unverified*
        // that `candidatesTokenCount` leaves thoughts out, so the sum is the gateway's reading).
        let input = number(meta, "promptTokenCount").unwrap_or(0)
            + number(meta, "toolUsePromptTokenCount").unwrap_or(0);
        let output = number(meta, "candidatesTokenCount").unwrap_or(0) + thoughts.unwrap_or(0);
        if number(meta, "promptTokenCount").is_none()
            && number(meta, "candidatesTokenCount").is_none()
        {
            return None;
        }
        Some(Usage {
            input_tokens: input,
            output_tokens: output,
            total_tokens: input + output,
            // Gemini reports no cache-write count in tokens: explicit caches are billed by storage time.
            cache_write_tokens: 0,
            cached_tokens: number(meta, "cachedContentTokenCount")
                .unwrap_or(0)
                .min(input),
            reasoning_tokens: thoughts.map(|t| t.min(output)),
            unreadable: crate::tokens::is_unreadable(
                meta,
                &[
                    "promptTokenCount",
                    "candidatesTokenCount",
                    "thoughtsTokenCount",
                    "toolUsePromptTokenCount",
                    "totalTokenCount",
                ],
            ),
        })
    }

    fn end(&mut self, events: &mut Vec<Event>) {
        self.done = true;
        let reason = self.finish.clone().unwrap_or_default();
        let meta = |finish: &str| ResponseMeta {
            usage: self.usage(),
            id: self.id.clone(),
            model: self.model.clone(),
            service_tier: None,
            finish_reasons: vec![finish.to_owned()],
            billing_id: None,
        };
        events.push(if self.blocked {
            Event::Done {
                ending: Ending::Incomplete,
                meta: meta("content_filter"),
            }
        } else {
            match reason.as_str() {
                "STOP" | "FINISH_REASON_UNSPECIFIED" | "" => Event::Done {
                    ending: Ending::Completed,
                    meta: meta(if self.tool_calls {
                        "tool_calls"
                    } else {
                        "stop"
                    }),
                },
                "MAX_TOKENS" | "CONTINUATION" => Event::Done {
                    ending: Ending::Length,
                    meta: meta("length"),
                },
                "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" => {
                    Event::Done {
                        ending: Ending::Incomplete,
                        meta: meta("content_filter"),
                    }
                }
                "MALFORMED_FUNCTION_CALL"
                | "UNEXPECTED_TOOL_CALL"
                | "TOO_MANY_TOOL_CALLS"
                | "MISSING_THOUGHT_SIGNATURE"
                | "MALFORMED_RESPONSE" => Event::Failed {
                    meta: meta("error"),
                },
                _ => Event::Done {
                    ending: Ending::Incomplete,
                    meta: meta("incomplete"),
                },
            }
        });
    }
}

impl WireDecoder for GeminiDecoder {
    fn feed(&mut self, data: &[u8]) -> Vec<Event> {
        let mut events = Vec::new();
        if self.done {
            return events;
        }
        let Ok(chunk) = serde_json::from_slice::<Value>(data) else {
            return events;
        };
        if chunk.get("error").is_some_and(Value::is_object) {
            self.done = true;
            events.push(Event::Failed {
                meta: ResponseMeta::default(),
            });
            return events;
        }
        if !self.started {
            self.started = true;
            self.id = chunk
                .get("responseId")
                .and_then(Value::as_str)
                .filter(|s| s.len() <= 256)
                .map(str::to_owned);
            self.model = chunk
                .get("modelVersion")
                .and_then(Value::as_str)
                .filter(|s| s.len() <= 256)
                .map(str::to_owned);
            events.push(Event::Created {
                id: self.id.clone(),
                created: None,
                meta: ResponseMeta {
                    id: self.id.clone(),
                    model: self.model.clone(),
                    ..ResponseMeta::default()
                },
            });
        }
        // Counts may come on every chunk and are cumulative: the last wins.
        if let Some(usage) = chunk.get("usageMetadata").filter(|u| u.is_object()) {
            self.usage = Some(usage.clone());
            // Metered only if the caller leaves before the end (the usage tap decides); see `Event::Progress`.
            events.extend(self.usage().map(|usage| Event::Progress { usage }));
        }
        let candidate = chunk.get("candidates").and_then(|c| c.get(0));
        if candidate.is_none()
            && chunk
                .get("promptFeedback")
                .and_then(|f| f.get("blockReason"))
                .is_some()
        {
            self.blocked = true;
        }
        let Some(candidate) = candidate else {
            return events;
        };
        for part in candidate
            .get("content")
            .and_then(|c| c.get("parts"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(call) = part.get("functionCall") {
                let name = call.get("name").and_then(Value::as_str).unwrap_or("");
                if name.is_empty() {
                    events.push(Event::Malformed);
                    continue;
                }
                self.calls += 1;
                self.tool_calls = true;
                let id = call
                    .get("id")
                    .and_then(Value::as_str)
                    .map_or_else(|| format!("call_{}", self.calls), str::to_owned);
                let signature = part.get("thoughtSignature").and_then(Value::as_str);
                events.push(Event::ToolCall {
                    call_id: encode_call_id(&id, signature),
                    name: name.to_owned(),
                    arguments: call
                        .get("args")
                        .cloned()
                        .unwrap_or_else(|| json!({}))
                        .to_string(),
                });
            } else if let Some(text) = part
                .get("text")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
            {
                // A part with `thought: true` is a summary of the thinking (needs `includeThoughts`).
                if part.get("thought").and_then(Value::as_bool) == Some(true) {
                    events.push(Event::Reasoning(text.to_owned()));
                } else {
                    events.push(Event::Text(text.to_owned()));
                }
            }
        }
        if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
            self.finish = Some(reason.to_owned());
        }
        events
    }

    fn finish(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        // The stream has no closing marker: an answer with a finish reason (or a blocked prompt) ends here.
        if !self.done && (self.finish.is_some() || self.blocked) {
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

    fn decode(chunks: &[Value]) -> Vec<Event> {
        let mut decoder = GeminiDecoder::new();
        let mut events: Vec<Event> = chunks
            .iter()
            .flat_map(|c| decoder.feed(c.to_string().as_bytes()))
            .collect();
        events.extend(decoder.finish());
        events
    }

    #[test]
    fn thoughts_text_a_signed_tool_call_and_usage_with_thinking_and_cache() {
        let events = decode(&[
            json!({"responseId": "r1", "modelVersion": "gemini-x", "candidates": [{"content": {"role": "model", "parts": [{"text": "hm", "thought": true}]}}]}),
            json!({"candidates": [{"content": {"parts": [{"text": "the answer"}]}}]}),
            json!({"candidates": [{"content": {"parts": [{"functionCall": {"name": "get", "args": {"a": 1}}, "thoughtSignature": "SIG"}]}, "finishReason": "STOP"}],
                "usageMetadata": {"promptTokenCount": 1000, "cachedContentTokenCount": 400, "candidatesTokenCount": 380, "thoughtsTokenCount": 120, "totalTokenCount": 1500}}),
        ]);
        assert!(matches!(&events[0], Event::Created { id: Some(id), .. } if id == "r1"));
        assert!(events.contains(&Event::Reasoning("hm".into())));
        assert!(events.contains(&Event::Text("the answer".into())));
        assert!(events.contains(&Event::ToolCall {
            call_id: "call_1~SIG".into(),
            name: "get".into(),
            arguments: "{\"a\":1}".into()
        }));
        let Some(Event::Done { ending, meta }) = events.last() else {
            panic!("{events:?}")
        };
        assert_eq!(*ending, Ending::Completed);
        let usage = meta.usage.expect("usage");
        assert_eq!(
            (
                usage.input_tokens,
                usage.cached_tokens,
                usage.output_tokens,
                usage.reasoning_tokens
            ),
            (1000, 400, 500, Some(120))
        );
        assert_eq!(meta.finish_reasons, ["tool_calls"]);
    }

    #[test]
    fn the_counts_of_every_chunk_are_progress_and_the_last_wins() {
        let events = decode(&[
            json!({"candidates": [{"content": {"parts": [{"text": "a"}]}}], "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 1}}),
            json!({"candidates": [{"content": {"parts": [{"text": "b"}]}}], "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 4}}),
        ]);
        let progress: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::Progress { usage } => Some((usage.input_tokens, usage.output_tokens)),
                _ => None,
            })
            .collect();
        assert_eq!(progress, [(10, 1), (10, 4)]);
        let mut tap = crate::event::UsageTap::new();
        tap.feed(&events);
        assert_eq!(tap.finish().usage, None, "a cut answer is not metered");
        let mut tap = crate::event::UsageTap::new();
        tap.feed(&events);
        assert_eq!(
            tap.finish_caller_left().usage.map(|u| u.output_tokens),
            Some(4)
        );
    }

    #[test]
    fn finish_reasons_map_a_blocked_prompt_is_filtered_and_a_cut_stream_is_no_answer() {
        let length = decode(&[
            json!({"candidates": [{"content": {"parts": [{"text": "a"}]}, "finishReason": "MAX_TOKENS"}]}),
        ]);
        assert!(matches!(
            length.last(),
            Some(Event::Done {
                ending: Ending::Length,
                ..
            })
        ));
        let blocked = decode(&[json!({"promptFeedback": {"blockReason": "SAFETY"}})]);
        assert!(matches!(
            blocked.last(),
            Some(Event::Done {
                ending: Ending::Incomplete,
                ..
            })
        ));
        let failed =
            decode(&[json!({"candidates": [{"finishReason": "MISSING_THOUGHT_SIGNATURE"}]})]);
        assert!(matches!(failed.last(), Some(Event::Failed { .. })));
        let cut = decode(&[json!({"candidates": [{"content": {"parts": [{"text": "a"}]}}]})]);
        assert!(cut.iter().all(|e| !e.is_terminal()));
    }

    #[test]
    fn a_request_becomes_generate_content_and_a_signature_comes_back_out_of_the_call_id() {
        let body = json!({"model": "gemini-x", "instructions": "be brief", "max_output_tokens": 50, "reasoning": {"effort": "high"},
            "input": [
                {"role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"type": "function_call", "call_id": "call_1~SIG", "name": "get", "arguments": "{\"a\":1}"},
                {"type": "function_call_output", "call_id": "call_1~SIG", "output": "{\"temp\": 3}"}],
            "tools": [{"type": "function", "name": "get", "parameters": {"type": "object"}}],
            "tool_choice": {"type": "function", "name": "get"}});
        let request = to_gemini_request(
            body.as_object().unwrap(),
            GeminiSettings {
                thinking: GeminiThinking::Level,
            },
        )
        .unwrap();
        assert_eq!(request["systemInstruction"]["parts"][0]["text"], "be brief");
        assert_eq!(request["contents"][1]["role"], "model");
        assert_eq!(
            request["contents"][1]["parts"][0]["thoughtSignature"],
            "SIG"
        );
        assert_eq!(
            request["contents"][1]["parts"][0]["functionCall"]["id"],
            "call_1"
        );
        assert_eq!(
            request["contents"][2]["parts"][0]["functionResponse"],
            json!({"name": "get", "id": "call_1", "response": {"temp": 3}})
        );
        assert_eq!(request["generationConfig"]["maxOutputTokens"], 50);
        assert_eq!(
            request["generationConfig"]["thinkingConfig"],
            json!({"includeThoughts": true, "thinkingLevel": "high"})
        );
        assert_eq!(
            request["toolConfig"]["functionCallingConfig"]["allowedFunctionNames"][0],
            "get"
        );
        let plain =
            to_gemini_request(body.as_object().unwrap(), GeminiSettings::default()).unwrap();
        assert!(
            plain["generationConfig"]["thinkingConfig"]
                .get("thinkingLevel")
                .is_none()
        );
    }

    #[test]
    fn what_gemini_cannot_carry_here_is_refused_by_name_and_an_error_body_is_reshaped() {
        for body in [
            json!({"model": "m", "input": "x", "previous_response_id": "r"}),
            json!({"model": "m", "input": "x", "tools": [{"type": "web_search"}]}),
            json!({"model": "m", "input": "x", "tools": [{"type": "function"}]}),
            json!({"model": "m", "input": "x", "tool_choice": {"type": "function"}}),
            json!({"model": "m", "input": [{"type": "function_call_output", "call_id": "nope", "output": "x"}]}),
            json!({"model": "m", "input": [{"role": "user", "content": [{"type": "input_image", "image_url": "https://x/y.png"}]}]}),
        ] {
            assert!(
                to_gemini_request(body.as_object().unwrap(), GeminiSettings::default()).is_err(),
                "{body}"
            );
        }
        let error = error_to_openai(
            br#"{"error":{"code":429,"message":"quota","status":"RESOURCE_EXHAUSTED"}}"#,
        )
        .unwrap();
        assert_eq!(error["error"]["code"], "RESOURCE_EXHAUSTED");
    }
}

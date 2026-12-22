//! `POST {openai}/responses/input_tokens` (ADR-AG-0001): the input tokens a `responses.create` body would use,
//! counted without running the model. The body is OpenAI's `responses.input_tokens.count` (`model`, `input`,
//! `instructions`, `tools`, `text`, `reasoning`, `previous_response_id`, `conversation`, `tool_choice`,
//! `parallel_tool_calls`, `truncation`), the answer `{"object":"response.input_tokens","input_tokens":N}`.
//!
//! The call needs a caller and a model of the catalogue. It is **not metered** (no usage event) and the per-model
//! limits and the balance do not apply: nothing is generated and nothing is billed. The provider counts it when
//! it can ([`ModelProvider::count_input_tokens`]: OpenAI's own endpoint when the provider declares
//! `supports: [input_tokens]`; Anthropic's `count_tokens`; Gemini's `countTokens`). Otherwise the gateway counts with
//! the tokenizer the catalogue entry names (`countTokenizer`), by the rules of [`count_local`]. A model with
//! no tokenizer and no upstream count is refused 400 `input_tokens_unsupported`.

use std::sync::Arc;

use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use bytes::Bytes;
use serde_json::{Map, Value};
use tiktoken_rs::CoreBPE;

use crate::api::{FORWARDED, Gateway, caller_of};
use crate::catalogue::CountTokenizer;
use crate::chat::Unsupported;
use crate::error::GatewayError;
use crate::provider::{ProviderError, ResponsesEndpoint, UpstreamRequest, count_object};
use crate::signed_agents::SignedCall;
use crate::wire::Wire;

/// Tokens added to every message: OpenAI's cookbook figure for the current chat models ("How to count tokens with
/// tiktoken": `tokens_per_message = 3`, which covers the `<|start|>`, role marker and `<|end|>` framing).
const PER_MESSAGE: u64 = 3;
/// Tokens added to every reply: "every reply is primed with `<|start|>assistant<|message|>`" (same page).
const REPLY_PRIMER: u64 = 3;

/// The route's handler. See the module's text.
pub(crate) async fn count_input_tokens(
    State(gateway): State<Arc<Gateway>>,
    signed: Option<Extension<SignedCall>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let signed = signed.map(|Extension(call)| call);
    match count(&gateway, &headers, signed, &body).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn count(
    gateway: &Arc<Gateway>,
    headers: &HeaderMap,
    signed: Option<SignedCall>,
    body: &Bytes,
) -> Result<Response, GatewayError> {
    // The caller first: a call without identity is a 401 whatever its body. Nothing below meters, limits or bills.
    let caller = caller_of(gateway, headers, signed).await?;
    let Value::Object(mut request) = serde_json::from_slice::<Value>(body)
        .map_err(|_| GatewayError::InvalidRequest("the body is not JSON"))?
    else {
        return Err(GatewayError::InvalidRequest(
            "the body is not a JSON object",
        ));
    };
    let asked = request
        .get("model")
        .and_then(Value::as_str)
        .ok_or(GatewayError::InvalidRequest("`model` is missing"))?
        .to_owned();
    // A store that does not answer is a 503 for an own model, never a 404.
    crate::api::own_gate(gateway, Some(&caller), &asked).await?;
    let entry = gateway
        .catalogue
        .model(Some(&caller), &asked)
        .await
        .ok_or(GatewayError::ModelNotFound(asked))?;
    if entry.is_own() {
        return Err(GatewayError::OwnModelUnsupported);
    }
    let provider = gateway
        .providers
        .get(&entry.provider)
        .filter(|provider| provider.speaks(Wire::Responses))
        .ok_or(GatewayError::UnsupportedWire)?;

    // A file the call names counts as what the model would read: its marked text, or its bytes (ADR-AG-0009, decision 8).
    let files_held = match &gateway.files {
        Some(files) => files
            .resolve(&entry.provider, &caller, &mut request)
            .await
            .map_err(GatewayError::File)?,
        None => crate::input_files::Held::default(),
    };
    // The provider knows the model by its own name.
    let mut upstream = request.clone();
    upstream.insert(
        "model".to_owned(),
        Value::String(entry.provider_model.clone()),
    );
    let upstream_body = serde_json::to_vec(&upstream)
        .map_err(|_| GatewayError::InvalidRequest("the body could not be re-encoded"))?;
    let forwarded = FORWARDED
        .iter()
        .filter_map(|name| headers.get(name).map(|value| (name.clone(), value.clone())))
        .collect();
    let counted = provider
        .count_input_tokens(UpstreamRequest {
            body: Bytes::from(upstream_body),
            headers: forwarded,
            endpoint: Some(ResponsesEndpoint::InputTokens),
        })
        .await?;

    drop(files_held);
    let (status, body) = match counted {
        Some(answer) => (
            StatusCode::from_u16(answer.status).unwrap_or(StatusCode::BAD_GATEWAY),
            answer.body,
        ),
        None => {
            let tokenizer = entry
                .extras
                .count_tokenizer
                .ok_or_else(|| GatewayError::InputTokensUnsupported(entry.id.clone()))?;
            request.remove("model");
            // Encoding a large body is CPU work: off the async threads.
            let tokens = tokio::task::spawn_blocking(move || count_local(&request, tokenizer))
                .await
                .map_err(|_| ProviderError::Interrupted)?
                .map_err(ProviderError::Unsupported)?;
            (StatusCode::OK, count_object(tokens))
        }
    };
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    Ok(response)
}

fn bpe(tokenizer: CountTokenizer) -> &'static CoreBPE {
    match tokenizer {
        CountTokenizer::O200kBase => tiktoken_rs::o200k_base_singleton(),
        CountTokenizer::Cl100kBase => tiktoken_rs::cl100k_base_singleton(),
    }
}

/// The input tokens of a Responses request body, counted locally with `tokenizer`. The rules are OpenAI's cookbook
/// ones for chat messages, carried over to Responses items:
///
/// * Each message costs [`PER_MESSAGE`] plus the tokens of its role and of each text of its content. `instructions`
///   is one `system` message. A string `input` is one `user` message.
/// * A `function_call` is an `assistant` message of its `name` and its `arguments`; a `function_call_output` is a
///   `tool` message of its output.
/// * `tools` and a `json_schema` text format are counted as their compact JSON. This is an approximation:
///   OpenAI renders them in its own notation, which no page documents.
/// * The reply primer ([`REPLY_PRIMER`]) is added once.
/// * `reasoning` items are skipped. Special-token text inside a message is counted as plain text.
///
/// Not counted, so the count is lower than a real call's by about the size of the missing parts: `tool_choice`,
/// `reasoning`, `parallel_tool_calls`, `truncation` and the tool framing OpenAI adds. Refused, because the count would
/// be wrong by far more: images, files and audio, server-held state (`previous_response_id`, `conversation`), and
/// input items that are not messages, calls or call outputs.
///
/// # Errors
/// [`Unsupported`] for what cannot be counted here, naming what.
pub fn count_local(
    body: &Map<String, Value>,
    tokenizer: CountTokenizer,
) -> Result<u64, Unsupported> {
    let bpe = bpe(tokenizer);
    let text = |text: &str| bpe.count_ordinary(text) as u64;
    for key in ["previous_response_id", "conversation"] {
        if body.get(key).is_some_and(|v| !v.is_null()) {
            return Err(
                "server-held state (`previous_response_id`, `conversation`) cannot be counted without the stored conversation",
            );
        }
    }
    let message = |role: &str, texts: &[String]| {
        PER_MESSAGE + text(role) + texts.iter().map(|t| text(t)).sum::<u64>()
    };
    let mut total = REPLY_PRIMER;
    if let Some(instructions) = body.get("instructions").and_then(Value::as_str) {
        total += message("system", &[instructions.to_owned()]);
    }
    match body.get("input") {
        None | Some(Value::Null) => {}
        Some(Value::String(input)) => total += message("user", std::slice::from_ref(input)),
        Some(Value::Array(items)) => {
            for item in items {
                total += match item
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("message")
                {
                    "message" => {
                        let role = item.get("role").and_then(Value::as_str).unwrap_or("");
                        if !["system", "developer", "user", "assistant"].contains(&role) {
                            return Err("a message with no usable role");
                        }
                        let content = item.get("content").ok_or("a message with no content")?;
                        message(role, &content_texts(content)?)
                    }
                    "function_call" => {
                        let field = |key| {
                            item.get(key)
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                                .ok_or("a function_call with no name or arguments")
                        };
                        message("assistant", &[field("name")?, field("arguments")?])
                    }
                    "function_call_output" => {
                        let texts = match item.get("output") {
                            Some(Value::String(output)) => vec![output.clone()],
                            Some(parts @ Value::Array(_)) => content_texts(parts)?,
                            _ => return Err("a function_call_output with no output"),
                        };
                        message("tool", &texts)
                    }
                    "reasoning" => 0,
                    _ => return Err("an input item that cannot be counted here"),
                };
            }
        }
        Some(_) => return Err("`input` is neither a string nor a list"),
    }
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        total += tools
            .iter()
            .map(|tool| text(&tool.to_string()))
            .sum::<u64>();
    }
    if let Some(format) = body
        .get("text")
        .and_then(|t| t.get("format"))
        .filter(|f| f.get("type").and_then(Value::as_str) == Some("json_schema"))
    {
        total += text(&format.to_string());
    }
    Ok(total)
}

/// The texts of a message's content: a string, or parts of text. A part that is not text is refused.
fn content_texts(content: &Value) -> Result<Vec<String>, Unsupported> {
    match content {
        Value::String(content) => Ok(vec![content.clone()]),
        Value::Array(parts) => parts
            .iter()
            .map(|part| {
                let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
                let field = match kind {
                    "input_text" | "output_text" | "text" | "summary_text" => "text",
                    "refusal" => "refusal",
                    "input_image" | "input_file" | "input_audio" | "image_url" => {
                        return Err(
                            "an image, file or audio part cannot be counted without the provider",
                        );
                    }
                    _ => return Err("a content part that cannot be counted here"),
                };
                part.get(field)
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or("a text part with no text")
            })
            .collect(),
        _ => Err("a message whose content is neither text nor a list of parts"),
    }
}

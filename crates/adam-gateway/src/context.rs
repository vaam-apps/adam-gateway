//! `GET {openai}/responses/{response_id}/context` (ADR-AG-0007): how much of the model's context window a stored
//! conversation uses, and on what. `{response_id}` is the conversation's latest response.
//!
//! The read follows the other stored-response reads: it needs the caller (`401`), a store (`501`
//! `response_store_disabled`), and finds only the caller's own responses (another account's id is `404`). It is not metered,
//! the limits and the balance do not apply, and no provider is called.
//!
//! **The total is exact.** `used_tokens` is the last turn's usage, input plus output, as the next turn sends them: when the
//! gateway would rebuild the chain for the next turn (the provider keeps no responses, or the last turn was a background
//! one), it drops the reasoning items, so the last turn's reasoning tokens are taken off. `context_window` and
//! `max_output_tokens` are the catalogue's. **The split is estimated**, by the rules of the `adam-context` crate, and
//! scaled to the total. The mapping of stored items to that crate's items is [`items`].

use std::sync::Arc;

use adam_context::{
    Counting, Item, Kind, LastTurn, Part, ReasoningReplay, Tokenizer, estimate, free_tokens,
};
use axum::Json;
use axum::extract::{Extension, Path, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::api::Gateway;
use crate::catalogue::CountTokenizer;
use crate::error::GatewayError;
use crate::provider::ProviderError;
use crate::responses::{Link, chain, reader};
use crate::signed_agents::SignedCall;
use crate::store::valid_response_id;
use crate::tokens::Usage;

/// The route's handler. See the module's text.
pub(crate) async fn context(
    State(gateway): State<Arc<Gateway>>,
    signed: Option<Extension<SignedCall>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    match answer(&gateway, &headers, signed, &id).await {
        Ok(body) => Json(body).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn answer(
    gateway: &Arc<Gateway>,
    headers: &HeaderMap,
    signed: Option<Extension<SignedCall>>,
    id: &str,
) -> Result<Value, GatewayError> {
    let (caller, store) = reader(gateway, headers, signed).await?;
    if !valid_response_id(id) {
        return Err(GatewayError::ResponseNotFound(id.to_owned()));
    }
    let latest = store
        .get(&caller.account_id, id)
        .await
        .map_err(|_| {
            gateway.telemetry.response_store_failure("get");
            GatewayError::ResponseStoreUnavailable
        })?
        .ok_or_else(|| GatewayError::ResponseNotFound(id.to_owned()))?;
    let latest = crate::background::current(
        store.as_ref(),
        gateway.background.settings(),
        &caller.account_id,
        id,
        latest,
    )
    .await;
    let usage = latest
        .response
        .get("usage")
        .filter(|usage| usage.is_object())
        .and_then(Usage::from_openai)
        .ok_or_else(|| GatewayError::ContextUnavailable(id.to_owned()))?;
    // `cached_tokens` only when the answer named it: an absent figure is not a zero.
    let cached = latest
        .response
        .pointer("/usage/input_tokens_details/cached_tokens")
        .and_then(Value::as_u64)
        .map(|_| usage.cached_tokens);
    // The base entry, never `Catalogue::model`: on a model several providers serve, that picks an upstream and takes a
    // turn of the rotation. The window, the output limit and the tokenizer are the model's, whoever serves it.
    let model = gateway
        .catalogue
        .models(Some(&caller))
        .await
        .into_iter()
        .find(|entry| entry.id == latest.model)
        .ok_or_else(|| GatewayError::ModelNotFound(latest.model.clone()))?;
    // The next turn continues on the provider that answered this one when that provider keeps the chain; the gateway
    // rebuilds the chain otherwise, without its reasoning (`responses::continue_from`).
    let replay = if !latest.background
        && gateway
            .providers
            .get(&latest.provider)
            .is_some_and(|provider| provider.keeps_responses())
    {
        ReasoningReplay::Kept
    } else {
        ReasoningReplay::Dropped
    };
    let used = LastTurn {
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        reasoning_tokens: usage.reasoning_tokens,
    }
    .used_tokens(replay);
    let links = chain(
        store.as_ref(),
        &gateway.telemetry,
        &caller.account_id,
        id,
        latest,
    )
    .await?;
    let turns = links.len();
    let counting = match model.extras.count_tokenizer {
        Some(CountTokenizer::O200kBase) => Counting::Tokenizer(Tokenizer::O200kBase),
        Some(CountTokenizer::Cl100kBase) => Counting::Tokenizer(Tokenizer::Cl100kBase),
        None => Counting::Characters,
    };
    // Encoding a long conversation is CPU work: off the async threads.
    let breakdown = tokio::task::spawn_blocking(move || {
        estimate(&items(&links, replay), counting).scale_to(used)
    })
    .await
    .map_err(|_| ProviderError::Interrupted)?;
    Ok(json!({
        "object": "response.context",
        "response_id": id,
        "model": model.id,
        "context_window": model.context_length,
        "max_output_tokens": Some(model.max_completion_tokens).filter(|n| *n > 0),
        "used_tokens": used,
        "cached_tokens": cached,
        "free_tokens": free_tokens(model.context_length, used),
        // `adam-context`'s `serde` names: `estimated`, `estimated_by_characters`, `{"kind": "tool_calls", "tokens": N}`.
        "split": breakdown.split,
        "categories": breakdown.categories,
        "turns": turns,
    }))
}

/// The conversation as the next turn sends it, in `adam-context`'s items. `links` is newest first.
///
/// * The last turn's `instructions` (earlier ones are not carried over, OpenAI's rule), and its `tools`, each tool as its
///   compact JSON.
/// * Every turn, oldest first: its input items, then its output items.
/// * A message counts toward its role: `user`, `assistant`, and `system` or `developer` as instructions. An image, a file
///   or an audio part counts toward files.
/// * A function or custom tool call is its name and its arguments or input; a hosted tool call (`…_call`) is its JSON.
///   Their outputs (`…_output`) count as tool results.
/// * The gateway's own compaction item is its summary, as assistant text (the model wrote it). A provider's opaque one is
///   its `encrypted_content`, as assistant text. An `item_reference` counts nothing.
/// * Reasoning, when the next turn keeps it: a turn whose usage names its reasoning tokens counts that number; otherwise the
///   text of its reasoning items. When the next turn drops it, reasoning counts nothing.
fn items(links: &[Link], replay: ReasoningReplay) -> Vec<Item<'_>> {
    let mut out = Vec::new();
    if let Some((last, _)) = links.first() {
        match (&last.instructions, last.response.get("instructions")) {
            (Some(text), _) => out.push(Item::text(Kind::Instructions, text.as_str())),
            (None, Some(Value::String(text))) => {
                out.push(Item::text(Kind::Instructions, text.as_str()));
            }
            (None, Some(Value::Array(list))) => {
                for item in list {
                    push(&mut out, item, Some(Kind::Instructions));
                }
            }
            _ => {}
        }
        if let Some(tools) = last.response.get("tools").and_then(Value::as_array) {
            out.extend(
                tools
                    .iter()
                    .map(|tool| Item::text(Kind::Tools, tool.to_string())),
            );
        }
    }
    for (record, inputs) in links.iter().rev() {
        let outputs = record
            .response
            .get("output")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let counted = record
            .response
            .pointer("/usage/output_tokens_details/reasoning_tokens")
            .and_then(Value::as_u64);
        let reasoning_text = |item: &Value| {
            replay == ReasoningReplay::Kept
                && (counted.is_none() || !outputs.iter().any(|o| std::ptr::eq(o, item)))
        };
        for item in inputs.iter().chain(outputs) {
            if kind_of(item) == "reasoning" {
                if reasoning_text(item) {
                    out.push(Item::new(Kind::Reasoning, reasoning_parts(item)));
                }
            } else {
                push(&mut out, item, None);
            }
        }
        if replay == ReasoningReplay::Kept
            && let Some(tokens) = counted.filter(|n| *n > 0)
        {
            out.push(Item::new(Kind::Reasoning, vec![Part::Tokens(tokens)]));
        }
    }
    out
}

fn kind_of(item: &Value) -> &str {
    item.get("type")
        .and_then(Value::as_str)
        .unwrap_or(if item.get("role").is_some() {
            "message"
        } else {
            ""
        })
}

/// One stored item, unless it counts nothing. `forced` puts a message under that kind whatever its role.
fn push<'a>(out: &mut Vec<Item<'a>>, item: &'a Value, forced: Option<Kind>) {
    let text = |key: &str| item.get(key).and_then(Value::as_str).map(Part::text);
    let (kind, parts) = match kind_of(item) {
        "message" => {
            let kind = forced.unwrap_or(
                match item.get("role").and_then(Value::as_str).unwrap_or("") {
                    "assistant" => Kind::Assistant,
                    "system" | "developer" => Kind::Instructions,
                    _ => Kind::User,
                },
            );
            (kind, content_parts(item.get("content")))
        }
        "function_call" => (
            Kind::ToolCalls,
            [text("name"), text("arguments")]
                .into_iter()
                .flatten()
                .collect(),
        ),
        "custom_tool_call" => (
            Kind::ToolCalls,
            [text("name"), text("input")]
                .into_iter()
                .flatten()
                .collect(),
        ),
        "item_reference" => return,
        "compaction" => {
            let blob = item
                .get("encrypted_content")
                .and_then(Value::as_str)
                .unwrap_or("");
            let part = crate::compaction::decode(blob).map_or_else(|| Part::text(blob), Part::text);
            (Kind::Assistant, vec![part])
        }
        kind if kind.ends_with("_output") => {
            let parts = match item.get("output") {
                Some(Value::String(output)) => vec![Part::text(output.as_str())],
                Some(list @ Value::Array(_)) => content_parts(Some(list)),
                _ => vec![Part::text(without_id(item))],
            };
            (Kind::ToolResults, parts)
        }
        kind if kind.ends_with("_call") || kind.starts_with("mcp_") => {
            (Kind::ToolCalls, vec![Part::text(without_id(item))])
        }
        _ => (
            forced.unwrap_or(Kind::Assistant),
            vec![Part::text(without_id(item))],
        ),
    };
    out.push(Item::new(kind, parts));
}

/// An item's compact JSON without its `id`, which the next turn does not send.
fn without_id(item: &Value) -> String {
    match item {
        Value::Object(object) => {
            let mut object = object.clone();
            object.remove("id");
            Value::Object(object).to_string()
        }
        other => other.to_string(),
    }
}

/// The parts of a message's content: a string, or a list of parts. A part that is neither text nor media is its JSON.
fn content_parts(content: Option<&Value>) -> Vec<Part<'_>> {
    match content {
        Some(Value::String(text)) => vec![Part::text(text.as_str())],
        Some(Value::Array(parts)) => parts.iter().map(content_part).collect(),
        _ => Vec::new(),
    }
}

fn content_part(part: &Value) -> Part<'_> {
    let field = |key: &str| part.get(key).and_then(Value::as_str).unwrap_or("");
    match part.get("type").and_then(Value::as_str).unwrap_or("") {
        "input_text" | "output_text" | "text" | "summary_text" | "reasoning_text" => {
            Part::text(field("text"))
        }
        "refusal" => Part::text(field("refusal")),
        "input_image" | "image_url" | "image" => Part::Image,
        "input_file" | "file" => Part::File,
        "input_audio" | "audio" => Part::Audio,
        _ => Part::text(part.to_string()),
    }
}

/// The text of a reasoning item: its summary and its reasoning text. The encrypted content is not text.
fn reasoning_parts(item: &Value) -> Vec<Part<'_>> {
    ["summary", "content"]
        .iter()
        .filter_map(|key| item.get(*key).and_then(Value::as_array))
        .flatten()
        .map(content_part)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::StoredResponse;

    fn link(response: Value, inputs: Value, instructions: Option<&str>) -> Link {
        (
            StoredResponse {
                response,
                instructions: instructions.map(str::to_owned),
                model: "m".to_owned(),
                provider: "p".to_owned(),
                provider_model: None,
                background: false,
                previous: None,
            },
            inputs.as_array().cloned().unwrap_or_default(),
        )
    }

    fn kinds(items: &[Item<'_>]) -> Vec<Kind> {
        items.iter().map(|item| item.kind).collect()
    }

    #[test]
    fn a_chain_maps_oldest_first_with_the_last_instructions_and_tools() {
        let first = link(
            json!({"output": [
                {"type": "reasoning", "summary": [{"type": "summary_text", "text": "think"}]},
                {"type": "function_call", "name": "f", "arguments": "{}"}],
                "usage": {"output_tokens_details": {"reasoning_tokens": 40}}}),
            json!([{"type": "message", "role": "user", "content": [
                {"type": "input_text", "text": "hi"}, {"type": "input_image", "image_url": "data:"}]}]),
            Some("old"),
        );
        let last = link(
            json!({"output": [{"type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "done"}]}],
                "tools": [{"type": "function", "name": "f"}]}),
            json!([{"type": "function_call_output", "call_id": "c", "output": "42"},
                {"type": "item_reference", "id": "x"}]),
            Some("new"),
        );
        // Newest first, as `chain` gives them.
        let links = vec![last, first];
        let kept = items(&links, ReasoningReplay::Kept);
        assert_eq!(
            kinds(&kept),
            [
                Kind::Instructions,
                Kind::Tools,
                Kind::User,
                Kind::ToolCalls,
                Kind::Reasoning,
                Kind::ToolResults,
                Kind::Assistant
            ]
        );
        assert_eq!(kept[0].parts, [Part::text("new")]);
        assert_eq!(kept[2].parts, [Part::text("hi"), Part::Image]);
        // The turn's reasoning count stands for its reasoning items.
        assert_eq!(kept[4].parts, [Part::Tokens(40)]);
        let dropped = items(&links, ReasoningReplay::Dropped);
        assert!(!kinds(&dropped).contains(&Kind::Reasoning));
    }

    #[test]
    fn reasoning_with_no_count_is_its_text_and_compaction_is_its_summary() {
        let summary = crate::compaction::encode("earlier talk");
        let only = link(
            json!({"output": [{"type": "reasoning", "content": [{"type": "reasoning_text", "text": "hmm"}]}]}),
            json!([{"type": "compaction", "encrypted_content": summary},
                {"type": "web_search_call", "id": "ws", "status": "completed"}]),
            None,
        );
        let links = vec![only];
        let kept = items(&links, ReasoningReplay::Kept);
        assert_eq!(
            kinds(&kept),
            [Kind::Assistant, Kind::ToolCalls, Kind::Reasoning]
        );
        assert_eq!(kept[0].parts, [Part::text("earlier talk")]);
        assert_eq!(
            kept[1].parts,
            [Part::text(
                r#"{"status":"completed","type":"web_search_call"}"#
            )]
        );
        assert_eq!(kept[2].parts, [Part::text("hmm")]);
    }
}

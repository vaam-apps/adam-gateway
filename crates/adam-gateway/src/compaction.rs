//! Compaction (ADR-AG-0001, decision 9): `POST {openai}/responses/compact`, and the `compaction` item a later create
//! carries. Shapes follow the official `openai` Python SDK (`CompactedResponse`, `ResponseCompactionItem`).
//!
//! A Responses upstream that declares `compact` is called as it is. Any other is emulated: the gateway asks the same
//! model, through the normal call path, for a summary, and answers the user messages of the input as they are, then one
//! `compaction` item holding the summary. The item is opaque by contract, not secret: `agc1.` and the base64url of
//! `{"summary": …}`. It holds only the caller's own conversation.
//!
//! On a later create the gateway turns its own items back into a `developer` message **before any upstream**, a
//! Responses one included: no upstream can read the gateway's blob. An item that is not the gateway's (no `agc1.`
//! prefix) goes only to a Responses upstream.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Map, Value, json};

use crate::error::GatewayError;

/// What `encrypted_content` starts with when the gateway made the item.
pub const PREFIX: &str = "agc1.";

/// The text before the summary in the `developer` message that replaces a compaction item.
pub const SUMMARY_HEADING: &str = "Summary of the earlier conversation:\n";

/// The instruction of the summarising call (an emulated compact). A fixed text, never taken from a request. It asks
/// for a summary a model can continue from, in the conversation's own language, with nothing added.
pub const SUMMARY_INSTRUCTION: &str = "You compact a conversation. Write a summary of the conversation that follows, \
so that another assistant can continue it without the original. Keep the user's goals and requests, the facts and \
decisions reached, the names, numbers and identifiers that matter, work that is done and work still open, and the \
user's preferences. Use the language of the conversation. Write the summary only: no greeting, no comment on this task.";

/// The last turn of the summarising call, after the conversation, so the model writes the summary and does not
/// continue the conversation.
pub const SUMMARY_REQUEST: &str = "Write the summary of the conversation above now.";

/// The compaction item's `encrypted_content` for `summary`.
#[must_use]
pub fn encode(summary: &str) -> String {
    format!(
        "{PREFIX}{}",
        URL_SAFE_NO_PAD.encode(json!({"summary": summary}).to_string())
    )
}

/// The summary in an `agc1.` blob, or `None` when it is not a well-formed one.
#[must_use]
pub fn decode(encrypted: &str) -> Option<String> {
    let blob = encrypted.strip_prefix(PREFIX)?;
    let bytes = URL_SAFE_NO_PAD.decode(blob).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    value.get("summary")?.as_str().map(str::to_owned)
}

fn is_compaction(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("compaction")
}

fn gateways(item: &Value) -> Option<&str> {
    item.get("encrypted_content")
        .and_then(Value::as_str)
        .filter(|blob| blob.starts_with(PREFIX))
}

/// Replace each of the gateway's own `compaction` items of `request.input` with a `developer` message holding its
/// summary. Items that are not the gateway's stay.
///
/// # Errors
/// [`GatewayError::InvalidCompactionItem`] when an `agc1.` blob does not decode.
pub fn expand(request: &mut Value) -> Result<(), GatewayError> {
    let Some(items) = request.get_mut("input").and_then(Value::as_array_mut) else {
        return Ok(());
    };
    for item in items.iter_mut().filter(|item| is_compaction(item)) {
        let Some(blob) = gateways(item) else {
            continue;
        };
        let summary = decode(blob).ok_or(GatewayError::InvalidCompactionItem)?;
        *item = json!({"type": "message", "role": "developer", "content": format!("{SUMMARY_HEADING}{summary}")});
    }
    Ok(())
}

/// Whether `request.input` still holds a `compaction` item (after [`expand`], one that is not the gateway's).
#[must_use]
pub fn has_foreign(request: &Value) -> bool {
    request
        .get("input")
        .and_then(Value::as_array)
        .is_some_and(|items| items.iter().any(is_compaction))
}

fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}

/// The input as a list of items: a string is one user message.
fn items_of(input: &Value) -> Vec<Value> {
    match input {
        Value::String(text) => vec![json!({"type": "message", "role": "user", "content": text})],
        Value::Array(items) => items.clone(),
        _ => Vec::new(),
    }
}

/// The request of the summarising call: the conversation (its `instructions` as a first `developer` message), then
/// [`SUMMARY_REQUEST`], under [`SUMMARY_INSTRUCTION`]. Never stored upstream. `previous_response_id` goes on, so a
/// provider that holds the state resolves it and any other refuses it as it does a create.
///
/// # Errors
/// [`GatewayError::InvalidRequest`] when there is neither `input` nor `previous_response_id`.
pub fn summarising_request(request: &Value) -> Result<Value, GatewayError> {
    let previous = request
        .get("previous_response_id")
        .filter(|value| value.is_string());
    let mut input = items_of(request.get("input").unwrap_or(&Value::Null));
    if input.is_empty() && previous.is_none() {
        return Err(GatewayError::InvalidRequest("`input` is missing"));
    }
    if let Some(text) = request.get("instructions").and_then(Value::as_str) {
        input.insert(
            0,
            json!({"type": "message", "role": "developer", "content": text}),
        );
    }
    input.push(json!({"type": "message", "role": "user", "content": SUMMARY_REQUEST}));
    let mut out = Map::new();
    out.insert("model".to_owned(), request["model"].clone());
    out.insert("instructions".to_owned(), json!(SUMMARY_INSTRUCTION));
    out.insert("input".to_owned(), Value::Array(input));
    out.insert("store".to_owned(), Value::Bool(false));
    if let Some(previous) = previous {
        out.insert("previous_response_id".to_owned(), previous.clone());
    }
    Ok(Value::Object(out))
}

/// The user messages of the input, as they are but for what a returned item needs: a `type` and an `id`, and `content`
/// as a list of parts.
fn user_messages(input: &Value) -> Vec<Value> {
    items_of(input)
        .into_iter()
        .filter(|item| {
            matches!(
                item.get("type").and_then(Value::as_str),
                None | Some("message")
            ) && item.get("role").and_then(Value::as_str) == Some("user")
        })
        .filter_map(|item| {
            let Value::Object(mut message) = item else {
                return None;
            };
            message.insert("type".to_owned(), json!("message"));
            message
                .entry("id")
                .or_insert_with(|| Value::String(new_id("msg")));
            if let Some(Value::String(text)) = message.get("content") {
                let part = json!([{"type": "input_text", "text": text}]);
                message.insert("content".to_owned(), part);
            }
            Some(Value::Object(message))
        })
        .collect()
}

/// The text of a Responses answer: its `message` items' `output_text` parts, joined.
fn answer_text(response: &Value) -> String {
    let mut text = String::new();
    for item in response
        .get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("message"))
    {
        for part in item
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("output_text"))
        {
            text.push_str(part.get("text").and_then(Value::as_str).unwrap_or(""));
        }
    }
    text
}

fn no_usage() -> Value {
    json!({"input_tokens": 0, "input_tokens_details": {"cached_tokens": 0},
        "output_tokens": 0, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 0})
}

/// OpenAI's `CompactedResponse` for an emulated compact: `original` is the caller's request (its `input` after
/// [`expand`]), `summary_answer` the Responses answer of the summarising call, whose usage it carries. `None` when
/// the answer holds no text.
#[must_use]
pub fn compacted_response(original: &Value, summary_answer: &Value, now: u64) -> Option<Value> {
    let summary = answer_text(summary_answer);
    if summary.trim().is_empty() {
        return None;
    }
    let mut output = user_messages(original.get("input").unwrap_or(&Value::Null));
    output.push(
        json!({"type": "compaction", "id": new_id("cmp"), "encrypted_content": encode(&summary)}),
    );
    let usage = summary_answer
        .get("usage")
        .filter(|usage| usage.is_object())
        .cloned()
        .unwrap_or_else(no_usage);
    Some(json!({
        "id": new_id("resp"),
        "object": "response.compaction",
        "created_at": now,
        "output": output,
        "usage": usage,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blob_decodes_to_its_summary_and_nothing_else_does() {
        assert_eq!(decode(&encode("a b\nc")), Some("a b\nc".to_owned()));
        for bad in [
            "agc1.",
            "agc1.!!!",
            "agc1.e30",
            &format!("agc1.{}", URL_SAFE_NO_PAD.encode("not json")),
            &format!("agc1.{}", URL_SAFE_NO_PAD.encode(r#"{"summary":1}"#)),
            "gAAA.xxx",
        ] {
            assert_eq!(decode(bad), None, "{bad}");
        }
    }

    #[test]
    fn expand_replaces_the_gateways_items_only() {
        let mut request = json!({"input": [
            {"type": "message", "role": "user", "content": "hi"},
            {"type": "compaction", "id": "cmp_1", "encrypted_content": encode("earlier")},
            {"type": "compaction", "id": "cmp_2", "encrypted_content": "gAAAAfoo"},
        ]});
        expand(&mut request).unwrap();
        assert_eq!(request["input"][1]["role"], "developer");
        assert_eq!(
            request["input"][1]["content"],
            "Summary of the earlier conversation:\nearlier"
        );
        assert_eq!(request["input"][2]["encrypted_content"], "gAAAAfoo");
        assert!(has_foreign(&request));
        let mut bad = json!({"input": [{"type": "compaction", "encrypted_content": "agc1.%%"}]});
        assert!(matches!(
            expand(&mut bad),
            Err(GatewayError::InvalidCompactionItem)
        ));
    }

    #[test]
    fn the_summarising_request_is_fixed_and_unstored() {
        let request = json!({"model": "m", "instructions": "be brief", "input": "hello", "tools": [{"type": "web_search"}]});
        let out = summarising_request(&request).unwrap();
        assert_eq!(out["instructions"], SUMMARY_INSTRUCTION);
        assert_eq!(out["store"], false);
        assert!(out.get("tools").is_none());
        assert_eq!(out["input"][0]["role"], "developer");
        assert_eq!(out["input"][1]["content"], "hello");
        assert_eq!(out["input"][2]["content"], SUMMARY_REQUEST);
        assert!(summarising_request(&json!({"model": "m"})).is_err());
    }
}

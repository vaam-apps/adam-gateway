//! Shared by the tests of the call path: a fake provider on a local port that speaks the three wires an own key uses
//! (Responses, Messages, Chat Completions), and a gateway built over it with a debiting usage sink, so a test can prove that
//! nothing was charged. No real provider is ever called and no real key exists: the keys here are made up.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use adam_billing::FakeBilling;
use adam_gateway::debit::{DebitQueue, DebitSettings, DebitingSink};
use adam_gateway::own_keys::call::{DirectoryMeter, OwnCalls, OwnMeter};
use adam_gateway::own_keys::checker::Checker;
use adam_gateway::own_keys::directory::{
    DirEntry, KeyState, MemoryDirectory, OwnKeyDirectory, Reserve, StoreError,
};
use adam_gateway::own_keys::name::OwnModel;
use adam_gateway::own_keys::vault::MemoryVault;
use adam_gateway::own_keys::{OwnKeys, OwnProvider};
use adam_gateway::telemetry::Pipelines;
use adam_gateway::testkit::MemoryUsageSink;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::stream;
use opentelemetry_sdk::logs::InMemoryLogExporter;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, watch};

use crate::common::{self, Options};

/// A vault id that is shaped as one.
pub const VID: &str = "0123456789abcdef0123456789abcdef";
/// The made-up key of the owner. It is the planted one: no output may hold it.
pub const KEY: &str = "sk-PLANTED-ALICE-0123456789-SECRET";
/// The made-up key of a second version.
pub const KEY2: &str = "sk-PLANTED-ALICE-SECOND-VERSION-777";

/// One request the fake provider saw.
#[derive(Clone, Debug)]
pub struct Seen {
    pub path: String,
    pub authorization: Option<String>,
    pub api_key: Option<String>,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

/// A fake provider. The model the gateway sends (the provider's own id) says what it does.
///
/// `ok` answers; `e401`, `e429`, `e500`, `e402`, `e302` answer that status with a body that echoes the key it was sent;
/// `cut` streams and then breaks the connection; `gate` streams one event, waits for [`Fake::gate`], and then ends;
/// `nocount` answers with no usage; `slow` never answers in time.
pub struct Fake {
    pub base: String,
    pub seen: Arc<Mutex<Vec<Seen>>>,
    pub hits: Arc<AtomicUsize>,
    pub gate: watch::Sender<bool>,
    /// Where `e302` sends the call.
    pub location: Arc<Mutex<String>>,
    /// Answered by `e429` as `Retry-After`.
    pub retry_after: Arc<Mutex<Option<String>>>,
    /// The usage `ok` reports: input and output tokens.
    pub usage: Arc<Mutex<(u64, u64)>>,
    /// The `usage` object `ok` reports on the Responses wire, in place of the two numbers above.
    pub usage_raw: Arc<Mutex<Option<Value>>>,
}

#[derive(Clone)]
struct FakeState {
    seen: Arc<Mutex<Vec<Seen>>>,
    hits: Arc<AtomicUsize>,
    gate: watch::Receiver<bool>,
    location: Arc<Mutex<String>>,
    retry_after: Arc<Mutex<Option<String>>>,
    usage: Arc<Mutex<(u64, u64)>>,
    usage_raw: Arc<Mutex<Option<Value>>>,
}

fn sse(events: Vec<String>) -> Response {
    let body = Body::from_stream(stream::iter(
        events
            .into_iter()
            .map(|e| Ok::<_, io::Error>(Bytes::from(e))),
    ));
    let mut response = Response::new(body);
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, "text/event-stream".parse().unwrap());
    response
}

fn event(name: &str, value: &Value) -> String {
    format!("event: {name}\ndata: {value}\n\n")
}

async fn handler(State(state): State<FakeState>, request: Request<Body>) -> Response {
    state.hits.fetch_add(1, Ordering::SeqCst);
    let (parts, body) = request.into_parts();
    let bytes = axum::body::to_bytes(body, 1 << 22).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let text = |name: &str| {
        parts
            .headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    state.seen.lock().await.push(Seen {
        path: parts.uri.path().to_owned(),
        authorization: text("authorization"),
        api_key: text("x-api-key"),
        headers: header_pairs(&parts.headers),
        body: body.clone(),
    });
    let model = body["model"].as_str().unwrap_or("").to_owned();
    let echoed = text("authorization")
        .or_else(|| text("x-api-key"))
        .unwrap_or_default();
    let path = parts.uri.path().to_owned();
    let (input, output) = *state.usage.lock().await;
    if model == "g401" {
        let mut gate = state.gate.clone();
        let _ = gate.wait_for(|open| *open).await;
        return (
            StatusCode::UNAUTHORIZED,
            json!({"error": {"message": format!("Incorrect API key provided: {echoed}")}})
                .to_string(),
        )
            .into_response();
    }
    if let Some(status) = model.strip_prefix('e').and_then(|s| s.parse::<u16>().ok()) {
        let mut response = (
            StatusCode::from_u16(status).unwrap(),
            json!({"error": {"message": format!("Incorrect API key provided: {echoed}"), "type": "x", "code": "insufficient_quota"}}).to_string(),
        )
            .into_response();
        if status == 302 {
            let to = state.location.lock().await.clone();
            response
                .headers_mut()
                .insert(header::LOCATION, to.parse().unwrap());
        }
        if status == 429
            && let Some(value) = state.retry_after.lock().await.clone()
        {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, value.parse().unwrap());
        }
        return response;
    }
    if model == "slow" {
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
    let with_usage = model != "nocount" && model != "argsboth";
    let streaming = body["stream"] == json!(true);
    if path.ends_with("/messages") {
        return messages(&state, &model, input, output, &echoed).await;
    }
    if path.ends_with("/chat/completions") {
        return chat(&state, &model, input, output, with_usage, &echoed).await;
    }
    // The Responses wire.
    let usage = state.usage_raw.lock().await.clone().unwrap_or(
        json!({"input_tokens": input, "output_tokens": output, "total_tokens": input + output}),
    );
    let mut done = json!({"id": "resp_1", "object": "response", "model": model, "status": "completed",
        "output": [{"type": "message", "content": [{"type": "output_text", "text": "the answer"}]}]});
    if with_usage {
        done["usage"] = usage;
    }
    if model == "gatejson" {
        let mut gate = state.gate.clone();
        let _ = gate.wait_for(|open| *open).await;
    }
    if model == "cutjson" {
        let text = done.to_string();
        let half = text.len() / 2;
        let body = async_stream::stream! {
            yield Ok::<_, io::Error>(Bytes::from(text[..half].to_owned()));
            tokio::time::sleep(Duration::from_millis(100)).await;
            yield Err(io::Error::other("cut"));
        };
        let mut response = Response::new(Body::from_stream(body));
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        return response;
    }
    // A provider that does not stream: it refuses a streamed call with a 400 that names `stream`, and answers an unstreamed one.
    if (model == "nostream" || model == "nostreamgate") && body["stream"] == json!(true) {
        return (
            StatusCode::BAD_REQUEST,
            json!({"error": {"message": format!("Streaming is not supported: {echoed}"), "type": "invalid_request_error", "param": "stream", "code": null}}).to_string(),
        )
            .into_response();
    }
    if model == "ejson200" {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            json!({"id": "resp_1", "object": "response", "status": "failed",
                "error": {"code": "invalid_api_key", "message": format!("Incorrect API key provided: {echoed}")}})
            .to_string(),
        )
            .into_response();
    }
    if !streaming {
        if model == "nostreamgate" {
            let mut gate = state.gate.clone();
            let _ = gate.wait_for(|open| *open).await;
        }
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            done.to_string(),
        )
            .into_response();
    }
    let created = event(
        "response.created",
        &json!({"type": "response.created", "response": {"id": "resp_1", "model": model, "status": "in_progress"}}),
    );
    let delta = event(
        "response.output_text.delta",
        &json!({"type": "response.output_text.delta", "delta": "the answer"}),
    );
    let completed = event(
        "response.completed",
        &json!({"type": "response.completed", "response": done}),
    );
    let failed = event(
        "response.failed",
        &json!({"type": "response.failed", "response": {"id": "resp_1", "status": "failed",
            "error": {"code": "invalid_api_key", "message": format!("Incorrect API key provided: {echoed}")}}}),
    );
    let error = event(
        "error",
        &json!({"type": "error", "code": "invalid_api_key", "message": format!("Incorrect API key provided: {echoed}")}),
    );
    // A long answer that is never finished: 400 pieces of 100 bytes, then the stream waits for the gate.
    let mut big = vec![created.clone()];
    for _ in 0..400 {
        big.push(event(
            "response.output_text.delta",
            &json!({"type": "response.output_text.delta", "delta": "x".repeat(100)}),
        ));
    }
    // A tool call whose arguments are 400 bytes, and then the stream breaks.
    let tool = event(
        "response.output_item.done",
        &json!({"type": "response.output_item.done", "item": {"type": "function_call", "call_id": "c1", "name": "f",
            "arguments": "a".repeat(400)}}),
    );
    // 400 events of 100 bytes of one kind of content, and then the stream waits for the gate: the caller who leaves has them all.
    let kind_of = |name: &str| match name {
        "argsdelta" => Some("response.function_call_arguments.delta"),
        "refusal" => Some("response.refusal.delta"),
        "custom" => Some("response.custom_tool_call_input.delta"),
        "mcp" => Some("response.mcp_call_arguments.delta"),
        "reasoning" => Some("response.reasoning_text.delta"),
        "summary" => Some("response.reasoning_summary_text.delta"),
        "transcript" => Some("response.audio.transcript.delta"),
        // A type nobody here has heard of that carries content.
        "unknown" => Some("response.something_new.delta"),
        _ => None,
    };
    // A finished item whose log probabilities are 40,000 bytes, and a data URL of 400,000 bytes, and then the stream breaks.
    if model == "item-logprobs" {
        let item = json!({"type": "message", "id": "m", "role": "assistant",
            "content": [{"type": "output_text", "text": "hi", "logprobs": [{"token": "x".repeat(40_000)}]}]});
        let done = event(
            "response.output_item.done",
            &json!({"type": "response.output_item.done", "item": item}),
        );
        return cut(vec![created.clone(), done]);
    }
    if model == "item-fakeimage" {
        let item = json!({"type": "message", "id": "m", "role": "assistant",
            "content": [{"type": "output_text", "text": format!("data:image/png;base64,{}", "!".repeat(400_000))}]});
        let done = event(
            "response.output_item.done",
            &json!({"type": "response.output_item.done", "item": item}),
        );
        return cut(vec![created.clone(), done]);
    }
    if model == "item-dataimage" {
        let item = json!({"type": "message", "id": "m", "role": "assistant",
            "content": [{"type": "output_text", "text": format!("data:image/png;base64,{}", "x".repeat(400_000))}]});
        let done = event(
            "response.output_item.done",
            &json!({"type": "response.output_item.done", "item": item}),
        );
        return cut(vec![created.clone(), done]);
    }
    // A finished item that carries 40,000 bytes of one kind of content, and then the stream breaks.
    if let Some(kind) = model.strip_prefix("item-") {
        let big = "x".repeat(40_000);
        let item = match kind {
            "interp" => {
                json!({"type": "code_interpreter_call", "id": "i1", "container_id": "c", "code": big,
                "outputs": [{"type": "logs", "logs": "ok"}]})
            }
            "mcp" => {
                json!({"type": "mcp_call", "id": "m1", "name": "f", "arguments": "{}", "output": big})
            }
            "patch" => json!({"type": "apply_patch_call", "id": "p1", "call_id": "c",
                "operation": {"type": "update_file", "path": "a", "diff": big}}),
            "shell" => json!({"type": "shell_call", "id": "s1", "call_id": "c",
                "action": {"commands": ["x".repeat(20_000), "y".repeat(20_000)]}}),
            "encrypted" => {
                json!({"type": "reasoning", "id": "r1", "summary": [], "encrypted_content": big})
            }
            "refusal" => json!({"type": "message", "id": "m", "role": "assistant",
                "content": [{"type": "refusal", "refusal": big}]}),
            // One image: a flat amount, whatever the size of its picture.
            _ => {
                json!({"type": "image_generation_call", "id": "g1", "result": "x".repeat(400_000)})
            }
        };
        let done = event(
            "response.output_item.done",
            &json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        );
        return cut(vec![created.clone(), done]);
    }
    // Three partial images of 100,000 bytes each.
    if model == "partialimages" {
        let mut events = vec![created.clone()];
        for _ in 0..3 {
            events.push(event(
                "response.image_generation_call.partial_image",
                &json!({"type": "response.image_generation_call.partial_image", "item_id": "g1", "partial_image_index": 0,
                    "partial_image_b64": "x".repeat(100_000)}),
            ));
        }
        return cut(events);
    }
    // An object `delta` of 100 bytes in 400 pieces.
    if model == "objectdelta" {
        let mut events = vec![created.clone()];
        for _ in 0..400 {
            events.push(event(
                "response.code_interpreter_call.delta",
                &json!({"type": "response.code_interpreter_call.delta", "item_id": "i1", "delta": {"code": "x".repeat(60), "log": "y".repeat(40)}}),
            ));
        }
        return gated_after(state.gate.clone(), events);
    }
    // The same 400 bytes of arguments twice, as deltas and as the finished item, and a clean end without a count.
    if model == "argsboth" {
        let mut events = vec![created.clone()];
        for _ in 0..4 {
            events.push(event(
                "response.function_call_arguments.delta",
                &json!({"type": "response.function_call_arguments.delta", "delta": "a".repeat(100)}),
            ));
        }
        events.push(event(
            "response.output_item.done",
            &json!({"type": "response.output_item.done", "item": {"type": "function_call", "call_id": "c1", "name": "f", "arguments": "a".repeat(400)}}),
        ));
        events.push(completed.clone());
        return sse(events);
    }
    // The whole answer comes, and then the connection breaks.
    if model == "breakafter" {
        return cut(vec![created.clone(), delta.clone(), completed.clone()]);
    }
    // A final answer of 9 MiB in one event.
    if model == "huge" {
        let mut big = done.clone();
        big["output"][0]["content"][0]["text"] = json!("x".repeat(9 << 20));
        let last = event(
            "response.completed",
            &json!({"type": "response.completed", "response": big}),
        );
        return sse(vec![created.clone(), last]);
    }
    // A final answer of 17 MiB in one event: over the limit of an assembled call.
    if model == "toohuge" {
        let mut big = done.clone();
        big["output"][0]["content"][0]["text"] = json!("x".repeat(17 << 20));
        let last = event(
            "response.completed",
            &json!({"type": "response.completed", "response": big}),
        );
        return sse(vec![created.clone(), last]);
    }
    // 70 MiB of deltas, and a small final answer.
    if model == "manydeltas" {
        let mut events = vec![created.clone()];
        let piece = "x".repeat(1 << 20);
        for _ in 0..70 {
            events.push(event(
                "response.output_text.delta",
                &json!({"type": "response.output_text.delta", "delta": piece}),
            ));
        }
        events.push(completed.clone());
        return sse(events);
    }
    // The stream ends with an incomplete answer.
    if model == "incomplete" {
        let ended = event(
            "response.incomplete",
            &json!({"type": "response.incomplete", "response": {"id": "resp_1", "object": "response", "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"}, "output": [], "usage": {"input_tokens": 100, "output_tokens": 50, "total_tokens": 150}}}),
        );
        return sse(vec![created.clone(), delta.clone(), ended]);
    }
    if let Some(kind) = kind_of(model.as_str()) {
        let mut events = vec![created.clone()];
        for _ in 0..400 {
            events.push(event(
                kind,
                &json!({"type": kind, "delta": "x".repeat(100)}),
            ));
        }
        return gated_after(state.gate.clone(), events);
    }
    match model.as_str() {
        "big" => gated_after(state.gate.clone(), big),
        "tool" => cut(vec![created.clone(), tool]),
        "efailed" => sse(vec![created, delta, failed]),
        "eerror" => sse(vec![created, delta, error]),
        "gate2" => gated_after(state.gate.clone(), vec![created, delta, completed]),
        "cut" => cut(vec![created, delta]),
        "gate" => gated(state.gate.clone(), vec![created, delta], vec![completed]),
        _ => sse(vec![created, delta, completed]),
    }
}

/// A stream that sends `before` and then breaks the connection.
fn cut(before: Vec<String>) -> Response {
    // A pause before the break, so the headers and the events have reached the gateway.
    let body = async_stream::stream! {
        for e in before {
            yield Ok::<_, io::Error>(Bytes::from(e));
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        yield Err(io::Error::other("cut"));
    };
    let mut response = Response::new(Body::from_stream(body));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, "text/event-stream".parse().unwrap());
    response
}

/// A stream that sends `events`, and then waits for the gate before it ends.
fn gated_after(gate: watch::Receiver<bool>, events: Vec<String>) -> Response {
    let body = async_stream::stream! {
        for e in events {
            yield Ok::<_, io::Error>(Bytes::from(e));
        }
        let mut gate = gate;
        let _ = gate.wait_for(|open| *open).await;
    };
    let mut response = Response::new(Body::from_stream(body));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, "text/event-stream".parse().unwrap());
    response
}

/// A stream that sends `before`, waits for the gate, and sends `after`.
fn gated(gate: watch::Receiver<bool>, before: Vec<String>, after: Vec<String>) -> Response {
    let body = async_stream::stream! {
        for e in before {
            yield Ok::<_, io::Error>(Bytes::from(e));
        }
        let mut gate = gate;
        let _ = gate.wait_for(|open| *open).await;
        for e in after {
            yield Ok(Bytes::from(e));
        }
    };
    let mut response = Response::new(Body::from_stream(body));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, "text/event-stream".parse().unwrap());
    response
}

async fn messages(
    state: &FakeState,
    model: &str,
    input: u64,
    output: u64,
    echoed: &str,
) -> Response {
    // `usage_raw` is the provider's own usage object of the wire; `nocount` sends none.
    let raw = state.usage_raw.lock().await.clone();
    let start_usage = raw
        .clone()
        .unwrap_or(json!({"input_tokens": input, "output_tokens": 1}));
    let mut message = json!({"id": "msg_1", "type": "message", "role": "assistant", "model": model, "content": []});
    if model != "nocount" {
        message["usage"] = start_usage;
    }
    let start = event(
        "message_start",
        &json!({"type": "message_start", "message": message}),
    );
    let block = event(
        "content_block_start",
        &json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
    );
    let delta = event(
        "content_block_delta",
        &json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "the answer"}}),
    );
    let stop = event(
        "content_block_stop",
        &json!({"type": "content_block_stop", "index": 0}),
    );
    let mut end_body = json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null}});
    if model != "nocount" {
        end_body["usage"] = raw.unwrap_or(json!({"output_tokens": output}));
    }
    let end = event("message_delta", &end_body);
    let last = event("message_stop", &json!({"type": "message_stop"}));
    if model == "bigtool" || model == "bigthink" {
        let (open, delta_kind, member) = if model == "bigtool" {
            (
                json!({"type": "tool_use", "id": "t1", "name": "f", "input": {}}),
                "input_json_delta",
                "partial_json",
            )
        } else {
            (
                json!({"type": "thinking", "thinking": ""}),
                "thinking_delta",
                "thinking",
            )
        };
        let mut events = vec![
            start.clone(),
            event(
                "content_block_start",
                &json!({"type": "content_block_start", "index": 0, "content_block": open}),
            ),
        ];
        for _ in 0..400 {
            events.push(event(
                "content_block_delta",
                &json!({"type": "content_block_delta", "index": 0, "delta": {"type": delta_kind, member: "x".repeat(100)}}),
            ));
        }
        return gated_after(state.gate.clone(), events);
    }
    if model == "big" {
        let mut events = vec![start.clone(), block.clone()];
        for _ in 0..400 {
            events.push(event(
                "content_block_delta",
                &json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "x".repeat(100)}}),
            ));
        }
        return gated_after(state.gate.clone(), events);
    }
    match model {
        "err" => sse(vec![
            start,
            block,
            delta,
            event(
                "error",
                &json!({"type": "error", "error": {"type": "overloaded_error", "message": format!("Incorrect API key provided: {echoed}")}}),
            ),
        ]),
        "cut" => cut(vec![start, block, delta]),
        "gate" => gated(
            state.gate.clone(),
            vec![start, block, delta],
            vec![stop, end, last],
        ),
        _ => sse(vec![start, block, delta, stop, end, last]),
    }
}

async fn chat(
    state: &FakeState,
    model: &str,
    input: u64,
    output: u64,
    usage: bool,
    echoed: &str,
) -> Response {
    let chunk = |delta: Value, finish: Value| {
        format!(
            "data: {}\n\n",
            json!({"id": "c1", "model": model, "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
        )
    };
    let first = chunk(json!({"content": "the answer"}), Value::Null);
    let finish = chunk(json!({}), json!("stop"));
    let usage_body = state.usage_raw.lock().await.clone().unwrap_or(
        json!({"prompt_tokens": input, "completion_tokens": output, "total_tokens": input + output}),
    );
    let counted = format!(
        "data: {}\n\n",
        json!({"id": "c1", "model": model, "choices": [], "usage": usage_body})
    );
    let done = "data: [DONE]\n\n".to_owned();
    let tail = if usage {
        vec![finish, counted, done]
    } else {
        vec![finish, done]
    };
    if model == "bigtool" {
        let mut events = vec![format!(
            "data: {}\n\n",
            json!({"id": "c1", "model": model, "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "f", "arguments": ""}}]}, "finish_reason": null}]})
        )];
        for _ in 0..400 {
            events.push(format!(
                "data: {}\n\n",
                json!({"id": "c1", "model": model, "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "x".repeat(100)}}]}, "finish_reason": null}]})
            ));
        }
        return gated_after(state.gate.clone(), events);
    }
    match model {
        "err" => sse(vec![
            first,
            format!(
                "data: {}\n\n",
                json!({"error": {"message": format!("Incorrect API key provided: {echoed}"), "type": "x"}})
            ),
        ]),
        "cut" => cut(vec![first]),
        "gate" => gated(state.gate.clone(), vec![first], tail),
        _ => sse([vec![first], tail].concat()),
    }
}

fn header_pairs(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned()))
        .collect()
}

impl Fake {
    pub async fn start() -> Self {
        let (gate, opened) = watch::channel(false);
        let state = FakeState {
            seen: Arc::default(),
            hits: Arc::default(),
            gate: opened,
            location: Arc::new(Mutex::new("http://127.0.0.1:1/elsewhere".to_owned())),
            retry_after: Arc::default(),
            usage: Arc::new(Mutex::new((100, 50))),
            usage_raw: Arc::default(),
        };
        let app = Router::new().fallback(handler).with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            base,
            seen: state.seen,
            hits: state.hits,
            gate,
            location: state.location,
            retry_after: state.retry_after,
            usage: state.usage,
            usage_raw: state.usage_raw,
        }
    }

    pub fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    /// Let the calls that wait at the gate go on.
    pub fn open(&self) {
        self.gate.send_replace(true);
    }

    /// Close the gate again.
    pub fn close(&self) {
        self.gate.send_replace(false);
    }
}

/// The meter of the tests: the in-memory one, with a switch that makes the day's counter unreadable.
pub struct ToggleMeter {
    inner: DirectoryMeter,
    dir: Arc<MemoryDirectory>,
    /// When not 0, the cap of the key is lowered to this just before a booking is made: a cap changed after the call was admitted.
    pub lower_cap_on_reserve: std::sync::atomic::AtomicU64,
    /// A slow store: every correction waits this many milliseconds before it is written.
    pub adjust_delay_ms: std::sync::atomic::AtomicU64,
    /// When set, a booking waits here until another one has come: two calls that both passed the early check then book together.
    pub reserve_barrier: tokio::sync::Mutex<Option<Arc<tokio::sync::Barrier>>>,
    pub day_down: std::sync::atomic::AtomicBool,
    /// The counters can be read and cannot be written (a full or read-only Redis).
    pub write_down: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl OwnMeter for ToggleMeter {
    async fn day_tokens(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
    ) -> Result<u64, StoreError> {
        if self.day_down.load(Ordering::SeqCst) {
            return Err(StoreError);
        }
        self.inner.day_tokens(person, provider, day).await
    }
    async fn reserve(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
        tokens: u64,
        eid: &str,
    ) -> Result<Reserve, StoreError> {
        if self.write_down.load(Ordering::SeqCst) {
            return Err(StoreError);
        }
        let barrier = self.reserve_barrier.lock().await.clone();
        if let Some(barrier) = barrier {
            barrier.wait().await;
        }
        let lower = self.lower_cap_on_reserve.load(Ordering::SeqCst);
        if lower > 0 {
            self.dir.set_cap(person, provider, Some(lower)).await?;
        }
        self.inner.reserve(person, provider, day, tokens, eid).await
    }
    async fn adjust(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
        delta: i64,
        cid: &str,
    ) -> Result<(), StoreError> {
        if self.write_down.load(Ordering::SeqCst) {
            return Err(StoreError);
        }
        let delay = self.adjust_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        self.inner.adjust(person, provider, day, delta, cid).await
    }
    async fn served(
        &self,
        person: &str,
        provider: OwnProvider,
        name: &str,
        month: &str,
        tokens: u64,
        cid: &str,
    ) -> Result<(), StoreError> {
        if self.write_down.load(Ordering::SeqCst) {
            return Err(StoreError);
        }
        self.inner
            .served(person, provider, name, month, tokens, cid)
            .await
    }
    async fn touch(&self, person: &str, provider: OwnProvider, at: i64) -> Result<(), StoreError> {
        self.inner.touch(person, provider, at).await
    }
    async fn refuse(
        &self,
        person: &str,
        provider: OwnProvider,
        eid: &str,
        version: u64,
    ) -> Result<bool, StoreError> {
        self.inner.refuse(person, provider, eid, version).await
    }
}

/// The name of an own model of the owner, for a provider and the provider's own id.
pub fn name(provider: OwnProvider, id: &str) -> String {
    format!("own.{}.{id}", provider.id())
}

/// The directory entry of a key that is ready, with these model ids.
pub fn entry(provider: OwnProvider, ids: &[&str], version: u64, cap: Option<u64>) -> DirEntry {
    DirEntry {
        eid: String::new(),
        vault_id: VID.to_owned(),
        version,
        models: ids
            .iter()
            .map(|id| OwnModel {
                name: name(provider, id),
                id: (*id).to_owned(),
                label: (*id).to_owned(),
            })
            .collect(),
        state: KeyState::Ready,
        cap,
        last_used_at: None,
    }
}

/// A gateway with the owner's keys, a debiting sink over a fake treasury, and the fake provider behind every provider.
pub struct Rig {
    pub harness: common::Harness,
    pub fake: Fake,
    pub dir: Arc<MemoryDirectory>,
    pub vault: Arc<MemoryVault>,
    pub keys: Arc<OwnKeys>,
    pub billing: Arc<FakeBilling>,
    pub queue: DebitQueue,
    pub log: Arc<MemoryUsageSink>,
    pub meter: Arc<ToggleMeter>,
    /// What the gateway's metrics recorded.
    pub metrics: InMemoryMetricExporter,
    /// The test's clock, in unix seconds.
    pub clock: Arc<std::sync::atomic::AtomicI64>,
}

/// Unix seconds of an RFC 3339 time.
pub fn unix(time: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(time)
        .unwrap()
        .timestamp()
}

pub const ALICE: &str = "alice";

pub async fn rig() -> Rig {
    rig_with(Duration::from_secs(60), Options::default(), true).await
}

/// `signed`: the calls are signed calls (the stand-in of `common`); without it they come on the edge's identity headers.
pub async fn rig_with(read_timeout: Duration, options: Options, signed: bool) -> Rig {
    rig_full(read_timeout, options, signed, None).await
}

/// `memory`: the bytes that the calls on own models may hold at once on this replica, `None` for the gateway's default.
pub async fn rig_full(
    read_timeout: Duration,
    options: Options,
    signed: bool,
    memory: Option<usize>,
) -> Rig {
    let fake = Fake::start().await;
    let dir = Arc::new(MemoryDirectory::new());
    let vault = Arc::new(MemoryVault::new());
    let bases: HashMap<OwnProvider, String> = OwnProvider::ALL
        .into_iter()
        .map(|p| (p, fake.base.clone()))
        .collect();
    let keys = Arc::new(OwnKeys::new(
        OwnProvider::ALL,
        dir.clone(),
        vault.clone(),
        Checker::for_stub_servers_only(bases.clone(), Duration::from_secs(2)).unwrap(),
        Duration::from_secs(60),
    ));
    let clock = Arc::new(std::sync::atomic::AtomicI64::new(unix(
        "2026-12-22T10:00:00Z",
    )));
    let at = Arc::clone(&clock);
    let meter = Arc::new(ToggleMeter {
        inner: DirectoryMeter::new(dir.clone()),
        dir: dir.clone(),
        lower_cap_on_reserve: std::sync::atomic::AtomicU64::new(0),
        adjust_delay_ms: std::sync::atomic::AtomicU64::new(0),
        reserve_barrier: tokio::sync::Mutex::new(None),
        day_down: std::sync::atomic::AtomicBool::new(false),
        write_down: std::sync::atomic::AtomicBool::new(false),
    });
    let mut calls =
        OwnCalls::for_stub_servers_only(keys.clone(), meter.clone(), bases, read_timeout)
            .with_clock(Arc::new(move || {
                chrono::DateTime::from_timestamp(at.load(Ordering::SeqCst), 0).unwrap()
            }));
    if let Some(bytes) = memory {
        calls = calls.with_memory_limit(bytes);
    }
    let calls = Arc::new(calls);
    let metrics = InMemoryMetricExporter::default();
    let pipelines = Pipelines::with_exporters(
        "test",
        InMemorySpanExporter::default(),
        metrics.clone(),
        InMemoryLogExporter::default(),
    );
    let billing = Arc::new(FakeBilling::new());
    let queue = DebitQueue::spawn(
        billing.clone(),
        DebitSettings {
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(40),
            flush_timeout: Duration::from_secs(5),
            ..DebitSettings::default()
        },
        pipelines.telemetry(),
    );
    let log = Arc::new(MemoryUsageSink::default());
    dir.put(
        ALICE,
        OwnProvider::Openai,
        &entry(
            OwnProvider::Openai,
            &[
                "ok",
                "cut",
                "gate",
                "g401",
                "big",
                "tool",
                "argsboth",
                "item-interp",
                "item-mcp",
                "item-patch",
                "item-shell",
                "item-encrypted",
                "item-refusal",
                "item-image",
                "partialimages",
                "breakafter",
                "huge",
                "manydeltas",
                "incomplete",
                "nostream",
                "nostreamgate",
                "item-logprobs",
                "item-dataimage",
                "item-fakeimage",
                "toohuge",
                "objectdelta",
                "argsdelta",
                "refusal",
                "custom",
                "mcp",
                "reasoning",
                "summary",
                "transcript",
                "unknown",
                "gatejson",
                "cutjson",
                "ejson200",
                "efailed",
                "eerror",
                "gate2",
                "err",
                "e400",
                "e403",
                "e404",
                "e422",
                "nocount",
                "slow",
                "e401",
                "e429",
                "e500",
                "e402",
                "e302",
            ],
            1,
            None,
        ),
    )
    .await
    .unwrap();
    vault.put(VID, OwnProvider::Openai, 1, KEY).await;
    let harness = common::start(Options {
        own_keys: Some(keys.clone()),
        own_calls: Some(calls),
        signed_stand_in: signed,
        usage: Some(Arc::new(DebitingSink::new(log.clone(), queue.clone()))),
        pipelines: Some(pipelines),
        ..options
    })
    .await;
    Rig {
        harness,
        fake,
        dir,
        vault,
        keys,
        billing,
        queue,
        log,
        meter,
        metrics,
        clock,
    }
}

/// What a call answered.
#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub headers: HeaderMap,
    pub text: String,
}

impl Reply {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or(Value::Null)
    }
}

impl Rig {
    /// A call to a door as `sub`, spent on `account`.
    pub async fn call_at(&self, path: &str, account: &str, sub: &str, body: &Value) -> Reply {
        let response = self
            .harness
            .client
            .post(format!("{}{path}", self.harness.base))
            .header("x-edge-verified", "1")
            .header("x-account-id", account)
            .header("x-edge-sub", sub)
            .json(body)
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let text = response.text().await.unwrap_or_default();
        Reply {
            status,
            headers,
            text,
        }
    }

    /// A call to the Responses door as the owner.
    pub async fn responses(&self, model: &str, stream: bool) -> Reply {
        self.call_at(
            "/openai/v1/responses",
            ALICE,
            ALICE,
            &json!({"model": model, "input": "hello there", "stream": stream}),
        )
        .await
    }

    /// Wait until the usage log holds `count` events.
    pub async fn usage(&self, count: usize) -> Vec<adam_gateway::usage::UsageEvent> {
        self.log.wait_for(count).await
    }

    /// The tokens counted today for the owner on a provider.
    pub async fn day_tokens(&self, provider: OwnProvider) -> u64 {
        self.dir
            .day_tokens(ALICE, provider, "20261222")
            .await
            .unwrap()
    }

    /// Wait until the day's counter reaches `tokens` (a stream is counted when it ends).
    pub async fn wait_day_tokens(&self, provider: OwnProvider, tokens: u64) -> u64 {
        for _ in 0..300 {
            let now = self.day_tokens(provider).await;
            if now >= tokens {
                return now;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.day_tokens(provider).await
    }

    /// Everything the treasury was asked, after the queue has had its time.
    pub async fn debited(&self) -> usize {
        // The queue sends from a task of its own, a moment after the answer.
        tokio::time::sleep(Duration::from_millis(150)).await;
        self.billing.calls().await.len()
    }
}

/// An identity that wrongly gives the edge's `x-edge-sub` as a person. The gateway's own identity does not; this one is here so that
/// the rule "own models on the signed path only" is held by the call path itself and not only by the identity.
pub struct PersonOnEdge;

#[async_trait::async_trait]
impl adam_gateway::identity::CallerIdentity for PersonOnEdge {
    async fn caller(
        &self,
        headers: &HeaderMap,
    ) -> Result<adam_gateway::identity::Caller, adam_gateway::identity::IdentityError> {
        let read = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        match (read("x-edge-verified").as_deref(), read("x-account-id")) {
            (Some("1"), Some(account_id)) => Ok(adam_gateway::identity::Caller {
                account_id,
                person_id: read("x-edge-sub"),
                azp: None,
                thread_id: None,
                message_id: None,
                project: None,
            }),
            _ => Err(adam_gateway::identity::IdentityError::Missing),
        }
    }
}

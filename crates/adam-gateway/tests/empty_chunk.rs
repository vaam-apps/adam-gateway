//! A streamed tool call whose arguments come in many small pieces. The gateway holds the pieces back and sends the call whole, so what
//! the caller gets, what is metered and what leaves on the wire must be the same as when the arguments come in one piece: a chunk that
//! carries only internal events never reaches a front door, the billing-id stamper or the wire. Over real HTTP connections (HTTP/1.1
//! and h2c) to the gateway, with a stub provider of our own that streams slowly, so each piece is a chunk of its own.
//!
//! `EMPTY_CHUNK_DUMP=<dir>` writes what each door answered, one file per door and provider, to compare two builds of the gateway.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use adam_billing::FakeBilling;
use adam_gateway::anthropic::AnthropicSettings;
use adam_gateway::chat::ChatFlavour;
use adam_gateway::debit::{DebitQueue, DebitSettings, DebitingSink};
use adam_gateway::provider::ModelProvider;
use adam_gateway::provider_anthropic::AnthropicMessages;
use adam_gateway::provider_chat::ChatCompletions;
use adam_gateway::store::{DEFAULT_RETENTION, MemoryResponseStore};
use adam_gateway::telemetry::Pipelines;
use adam_gateway::testkit::MemoryUsageSink;
use adam_gateway::wire::Wire;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{StatusCode, header};
use axum::response::Response;
use axum::routing::post;
use common::{Options, entry, start};
use opentelemetry_sdk::logs::InMemoryLogExporter;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// Pieces of the arguments of the tool call.
const PIECES: usize = 36;

fn arguments() -> String {
    format!(
        "{{\"city\":\"Paris\",\"note\":\"{}\"}}",
        "abcdefghij".repeat(PIECES)
    )
}

/// The arguments in `PIECES` parts (or one), cut anywhere.
fn parts(whole: bool) -> Vec<String> {
    let text = arguments();
    if whole {
        return vec![text];
    }
    let size = text.len().div_ceil(PIECES);
    text.as_bytes()
        .chunks(size)
        .map(|p| String::from_utf8(p.to_vec()).unwrap())
        .collect()
}

fn slowly(events: Vec<String>) -> Response {
    let body = async_stream::stream! {
        for e in events {
            yield Ok::<_, std::io::Error>(Bytes::from(e));
            tokio::time::sleep(Duration::from_millis(4)).await;
        }
    };
    let mut response = Response::new(Body::from_stream(body));
    *response.status_mut() = StatusCode::OK;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, "text/event-stream".parse().unwrap());
    response
}

async fn chat(body: Bytes) -> Response {
    let request: Value = serde_json::from_slice(&body).unwrap();
    let whole = request["model"].as_str().unwrap().starts_with("whole");
    let data = |value: Value| format!("data: {value}\n\n");
    let chunk = |delta: Value, finish: Value| {
        data(
            json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1_790_000_000,
            "model": "tool-0731", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}),
        )
    };
    let mut events = vec![
        chunk(
            json!({"role": "assistant", "content": "Let me look."}),
            Value::Null,
        ),
        chunk(
            json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "get_weather", "arguments": ""}}]}),
            Value::Null,
        ),
    ];
    for piece in parts(whole) {
        events.push(chunk(
            json!({"tool_calls": [{"index": 0, "function": {"arguments": piece}}]}),
            Value::Null,
        ));
    }
    events.push(chunk(json!({}), json!("tool_calls")));
    events.push(data(
        json!({"id": "chatcmpl-1", "model": "tool-0731", "choices": [], "usage": {"prompt_tokens": 1000, "completion_tokens": 500, "total_tokens": 1500}}),
    ));
    events.push("data: [DONE]\n\n".to_owned());
    slowly(events)
}

async fn messages(body: Bytes) -> Response {
    let request: Value = serde_json::from_slice(&body).unwrap();
    let whole = request["model"].as_str().unwrap().starts_with("whole");
    let event = |name: &str, value: Value| format!("event: {name}\ndata: {value}\n\n");
    let mut events = vec![
        event(
            "message_start",
            json!({"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": "tool-0731",
            "content": [], "usage": {"input_tokens": 500, "output_tokens": 1}}}),
        ),
        event(
            "content_block_start",
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ),
        event(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Let me look."}}),
        ),
        event(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        event(
            "content_block_start",
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {}}}),
        ),
    ];
    for piece in parts(whole) {
        events.push(event(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": piece}}),
        ));
    }
    events.push(event(
        "content_block_stop",
        json!({"type": "content_block_stop", "index": 1}),
    ));
    events.push(event(
        "message_delta",
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use", "stop_sequence": null}, "usage": {"output_tokens": 500}}),
    ));
    events.push(event("message_stop", json!({"type": "message_stop"})));
    slowly(events)
}

async fn stub() -> String {
    let app = Router::new()
        .route("/chat/completions", post(chat))
        .route("/messages", post(messages));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Upstream {
    Chat,
    Anthropic,
}

fn provider(kind: Upstream, base: &str) -> Arc<dyn ModelProvider> {
    match kind {
        Upstream::Chat => Arc::new(
            ChatCompletions::new(
                "stub".to_owned(),
                base,
                vec![Wire::Responses],
                Some("k".to_owned()),
                "openai".to_owned(),
                Duration::from_secs(10),
                ChatFlavour::default(),
            )
            .unwrap(),
        ),
        Upstream::Anthropic => Arc::new(
            AnthropicMessages::new(
                "stub".to_owned(),
                base,
                vec![Wire::Responses],
                Some("k".to_owned()),
                "anthropic".to_owned(),
                Duration::from_secs(10),
                AnthropicSettings::default(),
            )
            .unwrap(),
        ),
    }
}

#[derive(Clone, Copy, Debug)]
enum Door {
    Responses,
    Compact,
    Chat,
    Messages,
}

impl Door {
    const ALL: [Door; 4] = [Door::Responses, Door::Compact, Door::Chat, Door::Messages];

    fn path(self) -> &'static str {
        match self {
            Door::Responses | Door::Compact => "/openai/v1/responses",
            Door::Chat => "/openai/v1/chat/completions",
            Door::Messages => "/anthropic/v1/messages",
        }
    }

    fn body(self, model: &str) -> Value {
        match self {
            Door::Responses | Door::Compact => {
                json!({"model": model, "input": "hi", "stream": true})
            }
            Door::Chat => {
                json!({"model": model, "stream": true, "messages": [{"role": "user", "content": "hi"}]})
            }
            Door::Messages => {
                json!({"model": model, "stream": true, "max_tokens": 256, "messages": [{"role": "user", "content": "hi"}]})
            }
        }
    }

    fn accept(self) -> &'static str {
        match self {
            Door::Compact => "application/cbor-seq",
            _ => "text/event-stream",
        }
    }
}

/// What a door answered and what was metered.
struct Answer {
    status: u16,
    body: Vec<u8>,
    usage: String,
    /// What the treasury was asked to debit.
    debit: String,
    /// What a `GET` of the stored response answers, for the Responses doors.
    stored: String,
}

async fn ask(kind: Upstream, door: Door, model: &str) -> Answer {
    let base = stub().await;
    let pipelines = Pipelines::with_exporters(
        "test",
        InMemorySpanExporter::default(),
        InMemoryMetricExporter::default(),
        InMemoryLogExporter::default(),
    );
    let billing = Arc::new(FakeBilling::new());
    let queue = DebitQueue::spawn(
        billing.clone(),
        DebitSettings::default(),
        pipelines.telemetry(),
    );
    let log = Arc::new(MemoryUsageSink::default());
    let h = start(Options {
        provider: Some(provider(kind, &base)),
        models: Some(vec![
            entry("m-fragm", "fragm-model", &["text"]),
            entry("m-whole", "whole-model", &["text"]),
        ]),
        usage: Some(Arc::new(DebitingSink::new(log.clone(), queue))),
        pipelines: Some(pipelines),
        responses: Some(Arc::new(MemoryResponseStore::new(DEFAULT_RETENTION))),
        ..Options::default()
    })
    .await;
    let response = h
        .post(door.path(), &door.body(model))
        .header("accept", door.accept())
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = response.bytes().await.unwrap().to_vec();
    let mut usage = serde_json::to_value(log.wait_for(1).await).unwrap();
    // What differs from one call to the next: the ids, the times and the model's name in the test.
    for event in usage.as_array_mut().unwrap() {
        for key in [
            "event_id",
            "occurred_at",
            "duration_ms",
            "first_token_ms",
            "model",
            "trace",
        ] {
            event.as_object_mut().unwrap().remove(key);
        }
    }
    let mut debit = String::new();
    for _ in 0..300 {
        let recorded = billing.recorded().await;
        if !recorded.is_empty() {
            let mut text = format!("{recorded:?}");
            // The time of each record.
            let mut from = 0;
            while let Some(found) = text[from..].find("occurred_at: ") {
                let at = from + found + "occurred_at: ".len();
                let end = at + text[at..].find(" }").unwrap();
                text.replace_range(at..end, "T");
                from = at;
            }
            debit = normalised(text.as_bytes());
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut stored = String::new();
    if matches!(door, Door::Responses) {
        let text = String::from_utf8_lossy(&body).into_owned();
        let id = text
            .split("\"id\":\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or("")
            .to_owned();
        let got = h
            .client
            .get(format!("{}{}/{id}", h.base, door.path()))
            .header("x-edge-verified", "1")
            .header("x-account-id", "acc_test")
            .header("x-edge-kind", "phone")
            .send()
            .await
            .unwrap();
        let status = got.status().as_u16();
        let text = got.bytes().await.unwrap();
        stored = format!("{status} {}", normalised(&text));
    }
    Answer {
        status,
        body,
        usage: usage.to_string(),
        debit,
        stored,
    }
}

/// Ids and times differ per call: a long token with a digit in it, and a long number, are replaced.
fn normalised(bytes: &[u8]) -> String {
    // The answer names the model of the call, and the two calls name different ones.
    let text = String::from_utf8_lossy(bytes)
        .replace("fragm-model", "MODEL")
        .replace("whole-model", "MODEL")
        .replace("m-fragm", "MODEL")
        .replace("m-whole", "MODEL");
    let mut out = String::new();
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        if (word.len() >= 12 && word.bytes().any(|b| b.is_ascii_digit()))
            || (word.len() >= 9 && word.bytes().all(|b| b.is_ascii_digit()))
        {
            out.push_str("ID");
        } else {
            out.push_str(word);
        }
        word.clear();
    };
    for c in text.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            word.push(c);
        } else {
            flush(&mut word, &mut out);
            out.push(c);
        }
    }
    flush(&mut word, &mut out);
    out
}

/// What a caller sees does not depend on how the provider cut the arguments of a tool call.
#[tokio::test]
async fn every_door_answers_the_same_whatever_the_pieces_of_a_tool_call() {
    for kind in [Upstream::Chat, Upstream::Anthropic] {
        for door in Door::ALL {
            let frag = ask(kind, door, "m-fragm").await;
            let whole = ask(kind, door, "m-whole").await;
            assert_eq!(frag.status, 200, "{kind:?} {door:?}");
            assert_eq!(whole.status, 200, "{kind:?} {door:?}");
            assert!(!frag.body.is_empty());
            if let Ok(dir) = std::env::var("EMPTY_CHUNK_DUMP") {
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(format!("{dir}/{kind:?}-{door:?}.body"), &frag.body).unwrap();
                std::fs::write(format!("{dir}/{kind:?}-{door:?}.usage"), &frag.usage).unwrap();
                std::fs::write(format!("{dir}/{kind:?}-{door:?}.debit"), &frag.debit).unwrap();
                std::fs::write(format!("{dir}/{kind:?}-{door:?}.stored"), &frag.stored).unwrap();
                std::fs::write(
                    format!("{dir}/{kind:?}-{door:?}.norm"),
                    normalised(&frag.body),
                )
                .unwrap();
            }
            assert_eq!(
                normalised(&frag.body),
                normalised(&whole.body),
                "{kind:?} {door:?}: the bytes differ"
            );
            assert!(
                !frag.debit.is_empty(),
                "{kind:?} {door:?}: nothing was debited"
            );
            assert_eq!(
                frag.debit, whole.debit,
                "{kind:?} {door:?}: the debit differs"
            );
            assert_eq!(
                frag.stored, whole.stored,
                "{kind:?} {door:?}: the stored response differs"
            );
            assert_eq!(
                frag.usage, whole.usage,
                "{kind:?} {door:?}: the usage record differs"
            );
        }
    }
}

/// The body of an HTTP/1.1 chunked answer, as the chunk sizes on the wire. An empty chunk is the end of the body: one before the end would
/// cut the answer.
fn h1_chunk_sizes(wire: &[u8]) -> Vec<usize> {
    let head_end = wire.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let mut rest = &wire[head_end..];
    let mut sizes = Vec::new();
    loop {
        let line_end = rest.windows(2).position(|w| w == b"\r\n").unwrap();
        let size =
            usize::from_str_radix(std::str::from_utf8(&rest[..line_end]).unwrap(), 16).unwrap();
        sizes.push(size);
        if size == 0 {
            return sizes;
        }
        rest = &rest[line_end + 2 + size + 2..];
    }
}

/// HTTP/1.1: an answer that has tool-call pieces holds no empty chunk before its last one.
#[tokio::test]
async fn no_empty_chunk_leaves_on_http_1() {
    for kind in [Upstream::Chat, Upstream::Anthropic] {
        let base = stub().await;
        let h = start(Options {
            provider: Some(provider(kind, &base)),
            models: Some(vec![entry("m-fragm", "fragm-model", &["text"])]),
            ..Options::default()
        })
        .await;
        let body = Door::Responses.body("m-fragm").to_string();
        let addr = h.base.trim_start_matches("http://").to_owned();
        let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
        let request = format!(
            "POST /openai/v1/responses HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\nx-edge-verified: 1\r\nx-account-id: acc_test\r\nx-edge-kind: phone\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut wire = Vec::new();
        stream.read_to_end(&mut wire).await.unwrap();
        let head = String::from_utf8_lossy(&wire[..40]).into_owned();
        assert!(head.starts_with("HTTP/1.1 200"), "{kind:?}: {head}");
        let sizes = h1_chunk_sizes(&wire);
        assert_eq!(
            sizes.iter().filter(|s| **s == 0).count(),
            1,
            "{kind:?}: {sizes:?}"
        );
        assert!(sizes.len() > 1, "{kind:?}: {sizes:?}");
    }
}

/// The frames of an h2c answer to a prior-knowledge request: (type, flags, length) of each, until the stream ends.
async fn h2_frames(addr: &str, path: &str, accept: &str, body: &str) -> Vec<(u8, u8, usize)> {
    fn literal(out: &mut Vec<u8>, name: &str, value: &str) {
        out.push(0x00);
        out.push(u8::try_from(name.len()).unwrap());
        out.extend_from_slice(name.as_bytes());
        out.push(u8::try_from(value.len()).unwrap());
        out.extend_from_slice(value.as_bytes());
    }
    fn frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
        let len = payload.len() as u32;
        let mut out = vec![(len >> 16) as u8, (len >> 8) as u8, len as u8, kind, flags];
        out.extend_from_slice(&stream.to_be_bytes());
        out.extend_from_slice(payload);
        out
    }
    let mut block = vec![0x83, 0x86];
    // :path (name index 4) and :authority (name index 1), not indexed.
    block.push(0x04);
    block.push(u8::try_from(path.len()).unwrap());
    block.extend_from_slice(path.as_bytes());
    block.push(0x01);
    block.push(u8::try_from(addr.len()).unwrap());
    block.extend_from_slice(addr.as_bytes());
    literal(&mut block, "content-type", "application/json");
    literal(&mut block, "accept", accept);
    literal(&mut block, "x-edge-verified", "1");
    literal(&mut block, "x-account-id", "acc_test");
    literal(&mut block, "x-edge-kind", "phone");
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut out = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
    out.extend(frame(0x4, 0, 0, &[]));
    out.extend(frame(0x1, 0x4, 1, &block));
    out.extend(frame(0x0, 0x1, 1, body.as_bytes()));
    stream.write_all(&out).await.unwrap();
    let mut frames = Vec::new();
    loop {
        let mut head = [0u8; 9];
        stream.read_exact(&mut head).await.unwrap();
        let len = (usize::from(head[0]) << 16) | (usize::from(head[1]) << 8) | usize::from(head[2]);
        let mut payload = vec![0u8; len];
        stream.read_exact(&mut payload).await.unwrap();
        let id = u32::from_be_bytes([head[5], head[6], head[7], head[8]]) & 0x7fff_ffff;
        if id == 1 {
            frames.push((head[3], head[4], len));
            if head[4] & 0x1 != 0 && (head[3] == 0x0 || head[3] == 0x1) {
                return frames;
            }
        }
    }
}

/// HTTP/2 (h2c, prior knowledge): no DATA frame is empty unless it ends the stream, on every door. Proxies limit consecutive empty DATA
/// frames.
#[tokio::test]
async fn no_empty_data_frame_leaves_on_h2c() {
    let mut bad = Vec::new();
    for kind in [Upstream::Chat, Upstream::Anthropic] {
        for door in Door::ALL {
            let base = stub().await;
            let h = start(Options {
                provider: Some(provider(kind, &base)),
                models: Some(vec![entry("m-fragm", "fragm-model", &["text"])]),
                ..Options::default()
            })
            .await;
            let body = door.body("m-fragm").to_string();
            let addr = h.base.trim_start_matches("http://").to_owned();
            let frames = h2_frames(&addr, door.path(), door.accept(), &body).await;
            let data: Vec<_> = frames.iter().filter(|f| f.0 == 0x0).collect();
            assert!(!data.is_empty(), "{kind:?} {door:?}: {frames:?}");
            let empty = data.iter().filter(|f| f.2 == 0 && f.1 & 0x1 == 0).count();
            if let Ok(dir) = std::env::var("EMPTY_CHUNK_DUMP") {
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(
                    format!("{dir}/{kind:?}-{door:?}.frames"),
                    format!("{frames:?}"),
                )
                .unwrap();
            }
            if empty > 0 {
                bad.push(format!(
                    "{kind:?} {door:?}: {empty} empty DATA frames of {}",
                    data.len()
                ));
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

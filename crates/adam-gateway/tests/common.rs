//! A local stub provider and a gateway wired to it, over real sockets. No network beyond loopback.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

/// A call's id is a UUID v7 in Crockford base32: 26 characters of the alphabet, the first `0` to `7` (the owner's decision of
/// 2026-12-07). Panics with `id` when it is not.
pub fn assert_billing_id_form(id: &str) {
    const ALPHABET: &str = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    assert!(
        id.len() == 26
            && id.chars().all(|c| ALPHABET.contains(c))
            && matches!(id.as_bytes()[0], b'0'..=b'7'),
        "not a 26-character ULID text: {id:?}"
    );
}

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use adam_gateway::anthropic::AnthropicSettings;
use adam_gateway::api::{Gateway, router_under};
use adam_gateway::budget::{BudgetGate, BudgetMode, BudgetSource, Unwired};
use adam_gateway::catalogue::{ConfigCatalogue, DisplayPrice, ModelEntry, ModelExtras};
use adam_gateway::chat::ChatFlavour;
use adam_gateway::gemini::GeminiSettings;
use adam_gateway::identity::{CallerIdentity, EdgeHeaders};
use adam_gateway::provider::{ModelProvider, OpenAiCompatible, TransportMode};
use adam_gateway::provider_anthropic::AnthropicMessages;
use adam_gateway::provider_chat::ChatCompletions;
use adam_gateway::provider_gemini::GeminiGenerateContent;
use adam_gateway::provider_vertex::{AnthropicVertex, ServiceAccount, VertexSettings};
use adam_gateway::provider_ws::OpenAiWebSocket;
use adam_gateway::telemetry::{Pipelines, Telemetry};
use adam_gateway::testkit::MemoryUsageSink;
use adam_gateway::usage::UsageSink;
use adam_gateway::wire::Wire;
use axum::Router;
use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as UrlPath, RawQuery, State};
use axum::http::{HeaderMap, Response, StatusCode, header};
use axum::response::IntoResponse as _;
use axum::routing::post;
use bytes::Bytes;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Notify};

/// The key the stub expects, written to a file as production mounts it.
pub const PROVIDER_KEY: &str = "sk-test-provider-key-0123456789";

/// One request the stub saw.
#[derive(Clone, Debug)]
pub struct Seen {
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: Value,
}

/// What the stub's WebSocket side does with the next connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WsMode {
    /// Answer with the documented events.
    #[default]
    Answer,
    /// Refuse the upgrade with this HTTP status.
    Refuse(u16),
    /// Send the first events, then close without the terminal one.
    CloseMidStream,
}

#[derive(Default)]
pub struct Stub {
    pub ws_mode: Mutex<WsMode>,
    pub seen: Mutex<Vec<Seen>>,
    /// The streaming scripts wait here after their first event until a test says go.
    pub gate: Notify,
    /// The access tokens the stub's Google token endpoint has issued.
    pub tokens: std::sync::atomic::AtomicUsize,
}

/// A Google service account key made up for a test: a fresh RSA key, in the JSON file Google issues, whose `token_uri` is
/// `token_uri`.
pub fn test_service_account(token_uri: &str) -> String {
    use aws_lc_rs::encoding::AsDer as _;
    use base64::Engine as _;
    let pair = aws_lc_rs::rsa::KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).unwrap();
    let der: aws_lc_rs::encoding::Pkcs8V1Der<'static> = pair.as_der().unwrap();
    let body = base64::engine::general_purpose::STANDARD.encode(der.as_ref());
    let lines: Vec<&str> = body
        .as_bytes()
        .chunks(64)
        .map(|c| std::str::from_utf8(c).unwrap())
        .collect();
    json!({
        "type": "service_account",
        "project_id": "example-project",
        "private_key_id": "test-key-1",
        "private_key": format!("-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n", lines.join("\n")),
        "client_email": "gateway@example-project.iam.gserviceaccount.com",
        "client_id": "1",
        "token_uri": token_uri,
    })
    .to_string()
}

/// An Anthropic provider on Vertex AI (id `stub`, project `example-project`) whose Vertex endpoint and token endpoint are
/// the stub at `addr` (`start_stub`), with a service account key made up for the test. For `Options::provider`.
pub fn vertex_provider(
    addr: std::net::SocketAddr,
    region: &str,
    settings: AnthropicSettings,
) -> Arc<dyn ModelProvider> {
    let account =
        ServiceAccount::from_json(&test_service_account(&format!("http://{addr}/token"))).unwrap();
    Arc::new(
        AnthropicVertex::new(
            "stub".to_owned(),
            &format!("http://{addr}/v1"),
            vec![Wire::Responses],
            Arc::new(account),
            "gcp.vertex_ai".to_owned(),
            Duration::from_secs(10),
            settings,
            VertexSettings {
                project: "example-project".to_owned(),
                region: region.to_owned(),
                anthropic_version: adam_gateway::provider_vertex::DEFAULT_ANTHROPIC_VERSION
                    .to_owned(),
            },
        )
        .unwrap(),
    )
}

fn record(stub: &Stub, path: &str, headers: &HeaderMap, body: &Bytes) -> Value {
    let body: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let headers = headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                value.to_str().unwrap_or("").to_owned(),
            )
        })
        .collect();
    let seen = Seen {
        path: path.to_owned(),
        headers,
        body: body.clone(),
    };
    // The tests that assert on `seen` call one at a time. Only the by-hand load measurement calls
    // concurrently, and it reads nothing back: a call that finds the list busy is not recorded.
    if let Ok(mut list) = stub.seen.try_lock() {
        list.push(seen);
    }
    body
}

fn json_response(status: StatusCode, body: &Value) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// `provider model` -> the script: `json-*` answers whole, `stream-*` streams, `fail-*` is a 429.
async fn responses(
    State(stub): State<Arc<Stub>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response<Body> {
    let request = record(&stub, "/responses", &headers, &body);
    let model = request["model"].as_str().unwrap_or("").to_owned();
    if model.starts_with("fail") {
        return json_response(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({"error": {"message": "slow down", "type": "rate_limit"}}),
        );
    }
    // A llama.cpp server whose model wrote a tool call that never closed its string.
    if model.starts_with("badargs") {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({"error": {"code": 500, "type": "server_error", "message": "Failed to parse tool call arguments as JSON: [json.exception.parse_error.101] parse error at line 3, column 23461: syntax error while parsing value - invalid string: missing closing quote; last read: '\"SECRET-MODEL-TEXT'"}}),
        );
    }
    // An error answer of 23 KB.
    if model.starts_with("hugeerr") {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({"error": {"message": "x".repeat(23_000)}}),
        );
    }
    let usage = json!({"input_tokens": 1000, "output_tokens": 500, "total_tokens": 1500,
        "input_tokens_details": {"cached_tokens": 400}, "output_tokens_details": {"reasoning_tokens": 120}});
    // A test that stores several responses names each one's id: `metadata.stub_id`.
    let id = request["metadata"]["stub_id"]
        .as_str()
        .unwrap_or("resp_abc")
        .to_owned();
    let response = json!({"id": id, "object": "response", "model": format!("{model}-0731"), "status": "completed",
        "output": [{"type": "message", "content": [{"type": "output_text", "text": "the answer"}]}], "usage": usage});
    // A llama.cpp-style thinking model on the Responses wire: a `reasoning` item, then the `message`. `rsn-*` answers whole,
    // `rsnstream-*` streams the reasoning as `response.reasoning_text.delta`; `*-summary-*` puts the reasoning in
    // `summary` (as `response.reasoning_summary_text.delta` on a stream); `*-nocount-*` reports no reasoning count and
    // `*-plain-*` has no reasoning at all.
    if model.starts_with("rsn") {
        return reasoning_script(stub, &model, &id, usage);
    }
    if model.starts_with("stream") {
        let first = format!(
            "event: response.created\ndata: {{\"type\":\"response.created\",\"response\":{{\"id\":\"{id}\",\"model\":\"m-0731\",\"status\":\"in_progress\"}}}}\n\n"
        );
        let last = format!(
            "event: response.completed\ndata: {}\n\n",
            json!({"type": "response.completed", "response": response})
        );
        let delta = format!(
            "event: response.output_text.delta\ndata: {}\n\n",
            json!({"type": "response.output_text.delta", "delta": "the answer"})
        );
        return sse(stub, vec![first], vec![delta, last]);
    }
    json_response(StatusCode::OK, &response)
}

fn reasoning_script(stub: Arc<Stub>, model: &str, id: &str, mut usage: Value) -> Response<Body> {
    let summary = model.contains("-summary-");
    if model.contains("-nocount-") {
        usage
            .as_object_mut()
            .unwrap()
            .remove("output_tokens_details");
    }
    let mut output = Vec::new();
    if !model.contains("-plain-") {
        output.push(if summary {
            json!({"id": "rs_1", "type": "reasoning", "content": [],
                "summary": [{"type": "summary_text", "text": "first"}, {"type": "summary_text", "text": "second"}]})
        } else {
            json!({"id": "rs_1", "type": "reasoning", "summary": [{"type": "summary_text", "text": "ignored"}],
                "content": [{"type": "reasoning_text", "text": "let me "}, {"type": "reasoning_text", "text": "think"}]})
        });
    }
    output.push(
        json!({"id": "msg_1", "type": "message", "role": "assistant",
        "content": [{"type": "output_text", "text": "the answer"}]}),
    );
    let response = json!({"id": id, "object": "response", "model": format!("{model}-0731"), "status": "completed",
        "output": output, "usage": usage});
    if !model.starts_with("rsnstream") {
        return json_response(StatusCode::OK, &response);
    }
    let event = |kind: &str, mut body: Value| {
        body["type"] = json!(kind);
        format!("event: {kind}\ndata: {body}\n\n")
    };
    let mut before = vec![event(
        "response.created",
        json!({"response": {"id": id, "model": "m-0731", "status": "in_progress"}}),
    )];
    if !model.contains("-plain-") {
        let (kind, pieces) = if summary {
            ("response.reasoning_summary_text.delta", ["first", "second"])
        } else {
            ("response.reasoning_text.delta", ["let me ", "think"])
        };
        for piece in pieces {
            before.push(event(
                kind,
                json!({"item_id": "rs_1", "output_index": 0, "delta": piece}),
            ));
        }
        before.push(event(
            "response.output_item.done",
            json!({"output_index": 0, "item": output[0]}),
        ));
    }
    let after = vec![
        event("response.output_text.delta", json!({"delta": "the answer"})),
        event("response.completed", json!({"response": response})),
    ];
    sse(stub, before, after)
}

/// `POST /responses/input_tokens`: OpenAI's count object; a `fail-*` model is a 429.
async fn responses_input_tokens(
    State(stub): State<Arc<Stub>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response<Body> {
    let request = record(&stub, "/responses/input_tokens", &headers, &body);
    if request["model"].as_str().unwrap_or("").starts_with("fail") {
        return json_response(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({"error": {"message": "slow down", "type": "rate_limit"}}),
        );
    }
    json_response(
        StatusCode::OK,
        &json!({"object": "response.input_tokens", "input_tokens": 123}),
    )
}

/// `DELETE /responses/{id}`: records the call; an id that starts with `resp_upfail` is a 500.
async fn delete_response(
    State(stub): State<Arc<Stub>>,
    UrlPath(id): UrlPath<String>,
    headers: HeaderMap,
) -> Response<Body> {
    record(
        &stub,
        &format!("DELETE /responses/{id}"),
        &headers,
        &Bytes::new(),
    );
    if id.starts_with("resp_upfail") {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({"error": {"message": "no"}}),
        );
    }
    json_response(
        StatusCode::OK,
        &json!({"id": id, "object": "response", "deleted": true}),
    )
}

/// `POST /responses/compact`: OpenAI's `CompactedResponse`, as a Responses upstream that implements it answers
/// (the model `fail-*` is a 429).
async fn responses_compact(
    State(stub): State<Arc<Stub>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response<Body> {
    let request = record(&stub, "/responses/compact", &headers, &body);
    if request["model"].as_str().unwrap_or("").starts_with("fail") {
        return json_response(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({"error": {"message": "slow down", "type": "rate_limit"}}),
        );
    }
    json_response(
        StatusCode::OK,
        &json!({"id": "resp_cmp_upstream", "object": "response.compaction", "created_at": 1_790_000_000,
            "output": [{"type": "compaction", "id": "cmp_upstream", "encrypted_content": "upstream-blob"}],
            "usage": {"input_tokens": 1200, "input_tokens_details": {"cached_tokens": 200},
                "output_tokens": 300, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 1500}}),
    )
}

/// `POST /messages/count_tokens`: Anthropic's `{"input_tokens": N}`; a `fail-*` model is a 429 in Anthropic's shape.
async fn messages_count_tokens(
    State(stub): State<Arc<Stub>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response<Body> {
    let request = record(&stub, "/messages/count_tokens", &headers, &body);
    if request["model"].as_str().unwrap_or("").starts_with("fail") {
        return json_response(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({"type": "error", "error": {"type": "rate_limit_error", "message": "slow down"}}),
        );
    }
    json_response(StatusCode::OK, &json!({"input_tokens": 77}))
}

/// `POST /chat/completions`: Chat Completions chunks, scripted by the provider's model name. `stream-*` waits for
/// the test's gate after its first chunk; `think-*` has reasoning; `tools-*` a tool call in pieces; `cut-*` stops
/// with no finish reason; `error-*` sends an error chunk; `or-*` is OpenRouter-shaped; `fail-*` is a 429.
async fn chat_completions(
    State(stub): State<Arc<Stub>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response<Body> {
    let request = record(&stub, "/chat/completions", &headers, &body);
    let model = request["model"].as_str().unwrap_or("").to_owned();
    if model.starts_with("fail") {
        return json_response(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({"error": {"message": "slow down", "type": "rate_limit"}}),
        );
    }
    let data = |value: Value| format!("data: {value}\n\n");
    let chunk = |delta: Value, finish: Value| {
        data(
            json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1_790_000_000,
            "model": format!("{model}-0731"), "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}),
        )
    };
    let usage = json!({"prompt_tokens": 1000, "completion_tokens": 500, "total_tokens": 1500,
        "prompt_tokens_details": {"cached_tokens": 400}, "completion_tokens_details": {"reasoning_tokens": 120}});
    let usage_chunk = data(
        json!({"id": "chatcmpl-1", "model": format!("{model}-0731"), "choices": [], "usage": usage}),
    );
    let done = "data: [DONE]\n\n".to_owned();
    let (before, after) = if model.starts_with("think") {
        (
            vec![chunk(
                json!({"role": "assistant", "reasoning_content": "let me think"}),
                Value::Null,
            )],
            vec![
                chunk(json!({"content": "the answer"}), json!("stop")),
                usage_chunk,
                done,
            ],
        )
    } else if model.starts_with("tools") {
        (
            vec![chunk(
                json!({"role": "assistant", "tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "get_weather", "arguments": ""}}]}),
                Value::Null,
            )],
            vec![
                chunk(
                    json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"city\":"}}]}),
                    Value::Null,
                ),
                chunk(
                    json!({"tool_calls": [{"index": 0, "function": {"arguments": "\"Paris\"}"}}]}),
                    json!("tool_calls"),
                ),
                usage_chunk,
                done,
            ],
        )
    } else if model.starts_with("badusage") {
        // A provider whose counts cannot be read: a negative count.
        let bad = data(
            json!({"id": "chatcmpl-1", "model": format!("{model}-0731"), "choices": [],
                "usage": {"prompt_tokens": -5, "completion_tokens": 7, "total_tokens": 2}}),
        );
        (
            vec![chunk(
                json!({"role": "assistant", "content": "the answer"}),
                Value::Null,
            )],
            vec![chunk(json!({}), json!("stop")), bad, done],
        )
    } else if model.starts_with("cut") {
        (
            vec![chunk(
                json!({"role": "assistant", "content": "the ans"}),
                Value::Null,
            )],
            vec![],
        )
    } else if model.starts_with("error") {
        (
            vec![chunk(
                json!({"role": "assistant", "content": "the ans"}),
                Value::Null,
            )],
            vec![data(
                json!({"error": {"message": "upstream broke", "code": 500}}),
            )],
        )
    } else if model.starts_with("mistral") {
        // Mistral-shaped (docs read 2026-12-02): `content` is an array of typed chunks while it thinks and
        // one list holds the closing thinking chunk and the first text chunk, then a plain string; the finish
        // chunk carries the usage; the arguments of a tool call are an object.
        (
            vec![chunk(
                json!({"role": "assistant", "content": [{"type": "thinking", "thinking": [{"type": "text", "text": "let me think"}]}]}),
                Value::Null,
            )],
            vec![
                chunk(
                    json!({"content": [{"type": "thinking", "thinking": [], "closed": true}, {"type": "text", "text": "the "}]}),
                    Value::Null,
                ),
                data(
                    json!({"id": "chatcmpl-1", "model": "mistral-model", "choices": [{"index": 0, "delta": {"content": "answer"}, "finish_reason": "stop"}], "usage": usage}),
                ),
                done,
            ],
        )
    } else if model.starts_with("or") {
        (
            vec![
                ": OPENROUTER PROCESSING\n\n".to_owned(),
                chunk(
                    json!({"role": "assistant", "content": "the answer"}),
                    Value::Null,
                ),
            ],
            vec![
                chunk(json!({"content": ""}), json!("stop")),
                data(
                    json!({"id": "chatcmpl-1", "model": "or-model", "choices": [{"index": 0, "delta": {}}], "usage": usage}),
                ),
                done,
            ],
        )
    } else {
        (
            vec![chunk(
                json!({"role": "assistant", "content": "the answer"}),
                Value::Null,
            )],
            vec![chunk(json!({}), json!("stop")), usage_chunk, done],
        )
    };
    if model.starts_with("stream")
        || model.starts_with("think")
        || model.starts_with("tools")
        || model.starts_with("cut")
        || model.starts_with("error")
        || model.starts_with("or")
        || model.starts_with("mistral")
    {
        // These wait for the gate after their first chunk, as the Responses stub's streams do.
        return sse(stub, before, after);
    }
    // Anything else answers at once.
    Response::builder()
        .status(200)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from(
            before.into_iter().chain(after).collect::<String>(),
        ))
        .unwrap()
}

/// `POST /messages`: Anthropic Messages events, scripted by the provider's model name like the other stubs
/// (`stream-*` waits for the gate after its first events; `think-*`, `tools-*`, `cut-*`, `error-*`, `fail-*`).
async fn messages(
    State(stub): State<Arc<Stub>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response<Body> {
    let request = record(&stub, "/messages", &headers, &body);
    let model = request["model"].as_str().unwrap_or("").to_owned();
    messages_script(stub, &model)
}

/// The Token endpoint of Google's OAuth2 (`POST /token`, the JWT bearer grant): each grant answers a new token,
/// `vertex-token-N`, valid for an hour. The form is recorded as JSON.
async fn google_token(
    State(stub): State<Arc<Stub>>,
    headers: HeaderMap,
    axum::extract::Form(form): axum::extract::Form<HashMap<String, String>>,
) -> Response<Body> {
    let body = Bytes::from(serde_json::to_vec(&form).unwrap());
    record(&stub, "/token", &headers, &body);
    let n = stub
        .tokens
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        + 1;
    json_response(
        StatusCode::OK,
        &json!({"access_token": format!("vertex-token-{n}"), "expires_in": 3600, "token_type": "Bearer"}),
    )
}

/// Vertex AI's Anthropic endpoint, `POST /v1/projects/{p}/locations/{l}/publishers/anthropic/models/{model}:streamRawPredict`:
/// a bearer token the stub's token endpoint issued, else Google's `401`; then the Messages script of the model in the path.
async fn vertex_predict(
    State(stub): State<Arc<Stub>>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response<Body> {
    record(&stub, uri.path(), &headers, &body);
    let issued = stub.tokens.load(std::sync::atomic::Ordering::SeqCst);
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if issued == 0 || bearer != format!("Bearer vertex-token-{issued}") {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({"error": {"code": 401, "message": "Request had invalid authentication credentials.", "status": "UNAUTHENTICATED"}}),
        );
    }
    let action = uri.path().rsplit('/').next().unwrap_or("");
    let model = action.split(':').next().unwrap_or("").to_owned();
    messages_script(stub, &model)
}

fn messages_script(stub: Arc<Stub>, model: &str) -> Response<Body> {
    let model = model.to_owned();
    if model.starts_with("fail") {
        return json_response(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({"type": "error", "error": {"type": "rate_limit_error", "message": "slow down"}, "request_id": "req_1"}),
        );
    }
    let event = |name: &str, value: Value| format!("event: {name}\ndata: {value}\n\n");
    let start = event(
        "message_start",
        json!({"type": "message_start", "message": {"id": "msg_1", "type": "message",
        "role": "assistant", "model": format!("{model}-0731"), "content": [],
        "usage": {"input_tokens": 500, "cache_creation_input_tokens": 100, "cache_read_input_tokens": 400, "output_tokens": 1}}}),
    );
    let block_start = |index: u64, block: Value| {
        event(
            "content_block_start",
            json!({"type": "content_block_start", "index": index, "content_block": block}),
        )
    };
    let delta = |index: u64, delta: Value| {
        event(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": index, "delta": delta}),
        )
    };
    let stop = |index: u64| {
        event(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": index}),
        )
    };
    let end = |reason: &str| {
        vec![
            event(
                "message_delta",
                json!({"type": "message_delta", "delta": {"stop_reason": reason, "stop_sequence": null}, "usage": {"output_tokens": 500}}),
            ),
            event("message_stop", json!({"type": "message_stop"})),
        ]
    };
    let ping = event("ping", json!({"type": "ping"}));
    let (before, after) = if model.starts_with("think") {
        (
            vec![
                start,
                block_start(0, json!({"type": "thinking", "thinking": ""})),
                delta(
                    0,
                    json!({"type": "thinking_delta", "thinking": "let me think"}),
                ),
            ],
            [
                vec![
                    delta(0, json!({"type": "signature_delta", "signature": "sig"})),
                    stop(0),
                    block_start(1, json!({"type": "text", "text": ""})),
                    delta(1, json!({"type": "text_delta", "text": "the answer"})),
                    stop(1),
                ],
                end("end_turn"),
            ]
            .concat(),
        )
    } else if model.starts_with("tools") {
        (
            vec![
                start,
                block_start(
                    0,
                    json!({"type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {}}),
                ),
            ],
            [
                vec![
                    delta(
                        0,
                        json!({"type": "input_json_delta", "partial_json": "{\"city\":"}),
                    ),
                    delta(
                        0,
                        json!({"type": "input_json_delta", "partial_json": "\"Paris\"}"}),
                    ),
                    stop(0),
                ],
                end("tool_use"),
            ]
            .concat(),
        )
    } else if model.starts_with("cut") {
        (
            vec![
                start,
                block_start(0, json!({"type": "text", "text": ""})),
                delta(0, json!({"type": "text_delta", "text": "the ans"})),
            ],
            vec![],
        )
    } else if model.starts_with("error") {
        (
            vec![
                start,
                block_start(0, json!({"type": "text", "text": ""})),
                delta(0, json!({"type": "text_delta", "text": "the ans"})),
            ],
            vec![event(
                "error",
                json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
            )],
        )
    } else {
        (
            vec![
                start,
                block_start(0, json!({"type": "text", "text": ""})),
                ping,
                delta(0, json!({"type": "text_delta", "text": "the answer"})),
            ],
            [vec![stop(0)], end("end_turn")].concat(),
        )
    };
    if model.starts_with("json") {
        return Response::builder()
            .status(200)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(Body::from(
                before.into_iter().chain(after).collect::<String>(),
            ))
            .unwrap();
    }
    sse(stub, before, after)
}

/// `POST /models/{model}:streamGenerateContent?alt=sse`: Gemini chunks, scripted by the model in the path like the
/// other stubs (`stream-*` waits for the gate after its first chunk; `think-*`, `tools-*`, `cut-*`, `fail-*`).
async fn generate_content(
    State(stub): State<Arc<Stub>>,
    UrlPath(rest): UrlPath<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Response<Body> {
    let path = format!("/models/{rest}?{}", query.unwrap_or_default());
    let mut request = record(&stub, &path, &headers, &body);
    let model = rest.split(':').next().unwrap_or("").to_owned();
    request["model"] = json!(model);
    if rest.ends_with(":countTokens") {
        return if model.starts_with("fail") {
            json_response(
                StatusCode::TOO_MANY_REQUESTS,
                &json!({"error": {"code": 429, "message": "quota", "status": "RESOURCE_EXHAUSTED"}}),
            )
        } else {
            json_response(StatusCode::OK, &json!({"totalTokens": 55}))
        };
    }
    if model.starts_with("fail") {
        return json_response(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({"error": {"code": 429, "message": "quota", "status": "RESOURCE_EXHAUSTED"}}),
        );
    }
    let chunk = |parts: Value, finish: Option<&str>, usage: bool| {
        let mut candidate = json!({"content": {"role": "model", "parts": parts}});
        if let Some(finish) = finish {
            candidate["finishReason"] = json!(finish);
        }
        let mut value = json!({"candidates": [candidate], "modelVersion": format!("{model}-0731"), "responseId": "resp-1"});
        if usage {
            value["usageMetadata"] = json!({"promptTokenCount": 1000, "cachedContentTokenCount": 400,
                "candidatesTokenCount": 380, "thoughtsTokenCount": 120, "totalTokenCount": 1500});
        }
        format!("data: {value}\r\n\r\n")
    };
    let (before, after) = if model.starts_with("think") {
        (
            vec![chunk(
                json!([{"text": "let me think", "thought": true}]),
                None,
                false,
            )],
            vec![chunk(json!([{"text": "the answer"}]), Some("STOP"), true)],
        )
    } else if model.starts_with("tools") {
        (
            vec![chunk(json!([{"text": "calling"}]), None, false)],
            vec![chunk(
                json!([{"functionCall": {"name": "get_weather", "args": {"city": "Paris"}}, "thoughtSignature": "SIGABC"}]),
                Some("STOP"),
                true,
            )],
        )
    } else if model.starts_with("cut") {
        (
            vec![chunk(json!([{"text": "the ans"}]), None, false)],
            vec![],
        )
    } else {
        (
            vec![chunk(json!([{"text": "the "}]), None, false)],
            vec![chunk(json!([{"text": "answer"}]), Some("STOP"), true)],
        )
    };
    if model.starts_with("json") {
        return Response::builder()
            .status(200)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(Body::from(
                before.into_iter().chain(after).collect::<String>(),
            ))
            .unwrap();
    }
    sse(stub, before, after)
}

/// The WebSocket side of `/responses`: the Responses WebSocket mode, with the events the SSE side sends.
async fn ws_responses(
    State(stub): State<Arc<Stub>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> axum::response::Response {
    let mode = *stub.ws_mode.lock().await;
    if let WsMode::Refuse(status) = mode {
        return StatusCode::from_u16(status).unwrap().into_response();
    }
    // Small buffers, as the gateway's side has, so a measurement is not dominated by the stub.
    upgrade
        .read_buffer_size(8 << 10)
        .write_buffer_size(0)
        .on_upgrade(move |socket| ws_session(stub, headers, socket, mode))
}

async fn ws_session(stub: Arc<Stub>, headers: HeaderMap, mut socket: WebSocket, mode: WsMode) {
    let Some(Ok(Message::Text(first))) = socket.recv().await else {
        return;
    };
    let request = record(
        &stub,
        "/responses (ws)",
        &headers,
        &Bytes::from(first.as_str().to_owned()),
    );
    let model = request["model"].as_str().unwrap_or("").to_owned();
    let send = |event: Value| Message::text(event.to_string());
    if model.starts_with("fail") {
        let _ = socket
            .send(send(json!({"type": "error", "status": 429,
                "error": {"message": "slow down", "type": "rate_limit"}})))
            .await;
        return;
    }
    if model.starts_with("late-fail") {
        let _ = socket
            .send(send(json!({"type": "response.created", "response": {"id": "resp_abc", "model": "m-0731", "status": "in_progress"}})))
            .await;
        let _ = socket
            .send(send(json!({"type": "error", "status": 429,
                "error": {"message": "slow down", "type": "rate_limit"}})))
            .await;
        return;
    }
    let usage = json!({"input_tokens": 1000, "output_tokens": 500, "total_tokens": 1500,
        "input_tokens_details": {"cached_tokens": 400}, "output_tokens_details": {"reasoning_tokens": 120}});
    let response = json!({"id": "resp_abc", "object": "response", "model": format!("{model}-0731"), "status": "completed",
        "output": [{"type": "message", "content": [{"type": "output_text", "text": "the answer"}]}], "usage": usage});
    let created = json!({"type": "response.created", "response": {"id": "resp_abc", "model": "m-0731", "status": "in_progress"}});
    let delta = json!({"type": "response.output_text.delta", "delta": "the answer"});
    let completed = json!({"type": "response.completed", "response": response});
    let events = if model.starts_with("stream") {
        vec![created, delta, completed]
    } else {
        vec![created, completed]
    };
    for (index, event) in events.into_iter().enumerate() {
        // As the SSE side does: a streaming script waits for the test's gate after its first event.
        if index == 1 && model.starts_with("stream") {
            stub.gate.notified().await;
        }
        if mode == WsMode::CloseMidStream && index == 2 {
            return;
        }
        if socket.send(send(event)).await.is_err() {
            return;
        }
    }
    // The client closes after the terminal event; wait for it so the close is orderly.
    let _ = socket.recv().await;
}

/// `before` is sent at once; `after` only when the test opens the gate.
fn sse(stub: Arc<Stub>, before: Vec<String>, after: Vec<String>) -> Response<Body> {
    let stream = async_stream_like(stub, before, after);
    Response::builder()
        .status(200)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from_stream(stream))
        .unwrap()
}

fn async_stream_like(
    stub: Arc<Stub>,
    before: Vec<String>,
    after: Vec<String>,
) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> {
    futures_util::stream::unfold(
        (stub, before, after, 0_u8),
        |(stub, mut before, mut after, phase)| async move {
            if !before.is_empty() {
                let next = before.remove(0);
                return Some((Ok(Bytes::from(next)), (stub, before, after, phase)));
            }
            if phase == 0 {
                stub.gate.notified().await;
            }
            if after.is_empty() {
                return None;
            }
            let next = after.remove(0);
            Some((Ok(Bytes::from(next)), (stub, before, after, 1)))
        },
    )
}

/// A stub provider on a free port.
pub async fn start_stub() -> (Arc<Stub>, std::net::SocketAddr) {
    let stub = Arc::new(Stub::default());
    let app = Router::new()
        .route("/v1/openai/responses", post(responses).get(ws_responses))
        .route(
            "/v1/openai/responses/input_tokens",
            post(responses_input_tokens),
        )
        .route(
            "/v1/openai/messages/count_tokens",
            post(messages_count_tokens),
        )
        .route("/v1/openai/responses/compact", post(responses_compact))
        .route(
            "/v1/openai/responses/{id}",
            axum::routing::delete(delete_response),
        )
        .route("/v1/openai/chat/completions", post(chat_completions))
        .route("/v1/openai/messages", post(messages))
        .route("/v1/openai/models/{*rest}", post(generate_content))
        .route("/token", post(google_token))
        .route(
            "/v1/projects/{project}/locations/{location}/publishers/anthropic/models/{action}",
            post(vertex_predict),
        )
        .with_state(Arc::clone(&stub));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (stub, addr)
}

pub fn price() -> DisplayPrice {
    // The listed (charged) price: USD 0.39 / 0.0117 / 1.17 per million tokens.
    DisplayPrice {
        input: 390_000_000,
        cached_input: 11_700_000,
        output: 1_170_000_000,
        ..DisplayPrice::default()
    }
}

pub fn entry(id: &str, provider_model: &str, input: &[&str]) -> ModelEntry {
    ModelEntry {
        id: id.to_owned(),
        name: format!("Test {id}"),
        provider: "stub".to_owned(),
        provider_model: provider_model.to_owned(),
        created: 1_790_000_000,
        context_length: 262_144,
        input_modalities: input.iter().map(|s| (*s).to_owned()).collect(),
        output_modalities: vec!["text".to_owned()],
        supported_parameters: vec!["tools".to_owned(), "max_tokens".to_owned()],
        top_provider_context_length: 262_144,
        max_completion_tokens: 16_384,
        price: price(),
        extras: ModelExtras::default(),
        billing: adam_gateway::catalogue::Billing::Priced,
    }
}

pub struct Harness {
    pub base: String,
    /// The gateway the server runs, for what `main` does around it (a stop).
    pub gateway: Arc<Gateway>,
    pub stub: Arc<Stub>,
    pub usage: Arc<MemoryUsageSink>,
    pub pipelines: Pipelines,
    pub client: reqwest::Client,
}

/// What `main` builds `ModelLimits` from, with the store and clock a test chooses.
pub struct LimitsSetup {
    pub window_secs: u64,
    pub default: Option<adam_gateway::config::ModelLimitSection>,
    pub models: std::collections::BTreeMap<String, adam_gateway::config::ModelLimitSection>,
    pub store: Arc<dyn adam_request_verify::ports::RateStore>,
    pub clock: Arc<dyn adam_request_verify::ports::Clock>,
}

pub struct Options {
    pub wires: Vec<Wire>,
    pub transport: TransportMode,
    /// A Chat Completions provider with this flavour, instead of a Responses one.
    pub chat: Option<ChatFlavour>,
    /// An Anthropic Messages provider with these settings.
    pub anthropic: Option<AnthropicSettings>,
    /// A Gemini provider with these settings.
    pub gemini: Option<GeminiSettings>,
    /// A provider the test built itself (its id `stub`, its own upstream), used instead of any of the above.
    pub provider: Option<Arc<dyn ModelProvider>>,
    pub budget: Option<(BudgetMode, Arc<dyn BudgetSource>)>,
    pub identity: Option<Arc<dyn CallerIdentity>>,
    /// The signed-agent path (`identity.signedAgents`), as `main` builds it.
    pub signed_agents: Option<Arc<adam_gateway::signed_agents::SignedAgents>>,
    /// The per-model rate limits (`limits`): window, default, each model's own, and the counters' store and clock.
    pub limits: Option<LimitsSetup>,
    /// The cap on a person's metered calls in flight (`budget.maxInFlight`, ADR-AG-0004), as `main` builds it.
    pub in_flight: Option<adam_gateway::in_flight::InFlight>,
    /// The caps on providers' calls in flight (`providers[].maxConcurrent`), by provider id, as `main` builds them.
    pub provider_caps: HashMap<String, adam_gateway::in_flight::ProviderCap>,
    pub usage: Option<Arc<dyn UsageSink>>,
    /// The response store (`responses.store`), as `main` builds it.
    pub responses: Option<Arc<dyn adam_gateway::store::ResponseStore>>,
    pub pipelines: Option<Pipelines>,
    pub key_file: Option<std::path::PathBuf>,
    pub models: Option<Vec<ModelEntry>>,
    /// The models that several providers serve (`models[].upstreams`), as `main` hands them to the catalogue.
    pub upstreams: std::collections::BTreeMap<String, Vec<adam_gateway::catalogue::Upstream>>,
    /// The API catalogue (ADR-0070), merged as `main` does.
    pub catalog: Option<adam_service::catalog::Catalog>,
    /// `listen.basePath`, as `main` applies it (default `/`).
    pub base_path: adam_service::base_path::BasePath,
    /// The surfaces' prefixes, as `main` applies them (default `/openai/v1`).
    pub surfaces: adam_gateway::api::Surfaces,
    /// `providers[].supports` of a Responses provider.
    pub supports: Vec<adam_gateway::provider::ResponsesEndpoint>,
    /// `providers[].keepsResponses` of a Responses provider (default `true`).
    pub keeps_responses: bool,
    /// The Responses WebSocket mode's limits (`responses.websocket`).
    pub websocket: adam_gateway::responses_ws::WebsocketSettings,
    /// How the replica runs background responses (`responses.background`).
    pub background: adam_gateway::background::BackgroundSettings,
    /// What a person's files become toward each provider (`providers[].files`), as `main` builds it.
    pub files: Option<Arc<adam_gateway::input_files::Files>>,
    /// The speech-to-text providers by id, as `main` builds them.
    pub transcribers: HashMap<String, Arc<dyn adam_gateway::transcribe::Transcriber>>,
    /// The limits of the speech doors.
    pub speech: adam_gateway::transcriptions::SpeechSettings,
    /// The text-to-speech providers by id, as `main` builds them.
    pub synthesizers: HashMap<String, Arc<dyn adam_gateway::synthesize::Synthesizer>>,
    /// The limits of the speech synthesis door.
    pub synthesis: adam_gateway::synthesis::SynthesisSettings,
    /// The live dictation session's limits.
    pub stream: adam_gateway::speech_stream::StreamSettings,
    /// A person's own model keys, as `main` builds them: the catalogue then lists the caller's own models.
    pub own_keys: Option<Arc<adam_gateway::own_keys::OwnKeys>>,
    /// The calls on a person's own models.
    pub own_calls: Option<Arc<adam_gateway::own_keys::call::OwnCalls>>,
    /// Stand in for the signed-agent path: a request with the edge's headers is read as a signed call of the person
    /// `x-edge-sub`. The real path is tested in `signed_agents.rs`; this one lets a test choose who calls.
    pub signed_stand_in: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            wires: vec![Wire::Responses],
            transport: TransportMode::Sse,
            chat: None,
            anthropic: None,
            gemini: None,
            provider: None,
            budget: None,
            identity: None,
            signed_agents: None,
            limits: None,
            in_flight: None,
            provider_caps: HashMap::new(),
            usage: None,
            responses: None,
            pipelines: None,
            key_file: None,
            models: None,
            upstreams: std::collections::BTreeMap::new(),
            catalog: None,
            base_path: adam_service::base_path::BasePath::root(),
            surfaces: adam_gateway::api::Surfaces::default(),
            supports: Vec::new(),
            keeps_responses: true,
            websocket: adam_gateway::responses_ws::WebsocketSettings::default(),
            background: adam_gateway::background::BackgroundSettings::default(),
            files: None,
            transcribers: HashMap::new(),
            speech: adam_gateway::transcriptions::SpeechSettings::default(),
            synthesizers: HashMap::new(),
            synthesis: adam_gateway::synthesis::SynthesisSettings::default(),
            stream: adam_gateway::speech_stream::StreamSettings::default(),
            own_keys: None,
            own_calls: None,
            signed_stand_in: false,
        }
    }
}

pub fn trusted() -> Arc<dyn CallerIdentity> {
    Arc::new(EdgeHeaders::edge_defaults())
}

pub async fn start(options: Options) -> Harness {
    let (stub, addr) = start_stub().await;
    // The provider key is read from a file, as the gateway does in production.
    let key = match &options.key_file {
        Some(path) => std::fs::read_to_string(path).unwrap().trim().to_owned(),
        None => PROVIDER_KEY.to_owned(),
    };
    let base = format!("http://{addr}/v1/openai");
    let supports = options.supports.clone();
    let keeps_responses = options.keeps_responses;
    let sse = |wires: Vec<Wire>, key: String| {
        OpenAiCompatible::new(
            "stub".to_owned(),
            &base,
            wires,
            Some(key),
            "openai".to_owned(),
            Duration::from_secs(10),
        )
        .unwrap()
        .with_supports(supports.clone())
        .with_keeps_responses(keeps_responses)
    };
    let provider: Arc<dyn ModelProvider> = if let Some(provider) = options.provider {
        provider
    } else if let Some(settings) = options.gemini {
        Arc::new(
            GeminiGenerateContent::new(
                "stub".to_owned(),
                &base,
                options.wires,
                Some(key),
                "gcp.gemini".to_owned(),
                Duration::from_secs(10),
                settings,
            )
            .unwrap(),
        )
    } else if let Some(settings) = options.anthropic.clone() {
        Arc::new(
            AnthropicMessages::new(
                "stub".to_owned(),
                &base,
                options.wires,
                Some(key),
                "anthropic".to_owned(),
                Duration::from_secs(10),
                settings,
            )
            .unwrap(),
        )
    } else if let Some(flavour) = options.chat {
        Arc::new(
            ChatCompletions::new(
                "stub".to_owned(),
                &base,
                options.wires,
                Some(key),
                "openai".to_owned(),
                Duration::from_secs(10),
                flavour,
            )
            .unwrap(),
        )
    } else {
        match options.transport {
            TransportMode::Sse => Arc::new(sse(options.wires, key)),
            mode => Arc::new(
                OpenAiWebSocket::new(
                    "stub".to_owned(),
                    &base,
                    options.wires.clone(),
                    Some(key.clone()),
                    "openai".to_owned(),
                    Duration::from_secs(10),
                    (mode == TransportMode::WebsocketThenSse).then(|| sse(options.wires, key)),
                )
                .unwrap()
                .with_keeps_responses(keeps_responses),
            ),
        }
    };
    let pipelines = options
        .pipelines
        .unwrap_or_else(|| Pipelines::without_export("test"));
    let telemetry: Telemetry = pipelines.telemetry();
    let usage = Arc::new(MemoryUsageSink::default());
    let (mode, source) = options
        .budget
        .unwrap_or((BudgetMode::Off, Arc::new(Unwired)));
    let configured: Arc<dyn adam_gateway::catalogue::Catalogue> = Arc::new(
        ConfigCatalogue::new(options.models.unwrap_or_else(|| {
            vec![
                entry("m-json", "json-model", &["text"]),
                entry("m-stream", "stream-model", &["text", "image"]),
                entry("m-fail", "fail-model", &["text"]),
                entry("m-late-fail", "late-fail-model", &["text"]),
            ]
        }))
        .with_upstreams(options.upstreams),
    );
    let catalogue: Arc<dyn adam_gateway::catalogue::Catalogue> = match &options.own_keys {
        Some(keys) => Arc::new(adam_gateway::own_keys::catalogue::OwnKeyCatalogue::new(
            configured,
            Arc::clone(keys),
        )),
        None => configured,
    };
    let gateway = Arc::new(Gateway {
        catalogue,
        providers: HashMap::from([("stub".to_owned(), provider)]),
        transcribers: options.transcribers,
        speech: options.speech,
        synthesizers: options.synthesizers,
        synthesis: options.synthesis,
        stream: adam_gateway::speech_stream::Stream::new(options.stream),
        identity: options.identity.unwrap_or_else(trusted),
        signed_agents: options.signed_agents,
        limits: options.limits.map(|l| {
            adam_gateway::limits::ModelLimits::new(
                l.window_secs,
                l.default,
                l.models,
                l.store,
                l.clock,
                telemetry.clone(),
            )
        }),
        in_flight: options.in_flight,
        provider_caps: options.provider_caps,
        responses: options.responses,
        budget: BudgetGate::new(mode, source, telemetry.clone()),
        usage: options
            .usage
            .unwrap_or_else(|| usage.clone() as Arc<dyn UsageSink>),
        telemetry,
        websocket: options.websocket,
        files: options.files,
        own_keys: options.own_keys,
        own_calls: options.own_calls,
        background: adam_gateway::background::Background::new(options.background),
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let served = Arc::clone(&gateway);
    let app = match options.catalog {
        Some(catalog) => {
            router_under(&options.base_path, &options.surfaces, served).merge(catalog.router())
        }
        None => router_under(&options.base_path, &options.surfaces, served),
    };
    let app = if options.signed_stand_in {
        app.layer(axum::middleware::from_fn(signed_stand_in))
    } else {
        app
    };
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Harness {
        base,
        gateway,
        stub,
        usage,
        pipelines,
        client: reqwest::Client::new(),
    }
}

/// A request with the edge's headers becomes a signed call of the person in `x-edge-sub`, spent on `x-account-id`.
async fn signed_stand_in(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let caller = {
        let read = |name: &str| {
            request
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        match (read("x-edge-verified").as_deref(), read("x-account-id")) {
            (Some("1"), Some(account)) => Some(adam_gateway::identity::Caller {
                person_id: read("x-edge-sub"),
                account_id: account,
                azp: Some("test/agent".to_owned()),
                thread_id: Some("thread-1".to_owned()),
                message_id: None,
                project: None,
            }),
            _ => None,
        }
    };
    if let Some(caller) = caller {
        request
            .extensions_mut()
            .insert(adam_gateway::signed_agents::SignedCall(Ok(caller)));
    }
    next.run(request).await
}

impl Harness {
    pub fn post(&self, path: &str, body: &Value) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}{path}", self.base))
            .header("x-edge-verified", "1")
            .header("x-account-id", "acc_test")
            .header("x-edge-kind", "phone")
            .json(body)
    }
}

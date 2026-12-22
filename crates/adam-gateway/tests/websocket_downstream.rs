//! The Responses WebSocket mode, served by the gateway (ADR-AG-0002): `GET {openai}/responses` with an upgrade.
//! The client here is a real WebSocket client against the router on a local listener, and the provider is the
//! stub of `common.rs`. (`websocket.rs` is the other direction: the gateway as a client of a provider.)
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use adam_gateway::budget::{BudgetDecision, BudgetMode};
use adam_gateway::chat::ChatFlavour;
use adam_gateway::responses_ws::WebsocketSettings;
use adam_gateway::telemetry::Pipelines;
use adam_gateway::testkit::FixedBudget;
use common::{Harness, Options, start};
use futures_util::{SinkExt as _, StreamExt as _};
use opentelemetry_sdk::logs::InMemoryLogExporter;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
use opentelemetry_sdk::trace::InMemorySpanExporter;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::{Error, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

const WAIT: Duration = Duration::from_secs(10);

/// Open a socket on `{openai}/responses`, with the edge's stamp (or without it).
async fn open(harness: &Harness, account: Option<&str>) -> Result<Client, Error> {
    let url = format!(
        "{}/openai/v1/responses",
        harness.base.replacen("http", "ws", 1)
    );
    let mut request = url.into_client_request().unwrap();
    if let Some(account) = account {
        let headers = request.headers_mut();
        headers.insert("x-edge-verified", "1".parse().unwrap());
        headers.insert("x-account-id", account.parse().unwrap());
        headers.insert("x-edge-kind", "phone".parse().unwrap());
    }
    connect_async(request).await.map(|(socket, _)| socket)
}

async fn connect(harness: &Harness) -> Client {
    open(harness, Some("acc_test")).await.unwrap()
}

async fn send(socket: &mut Client, event: &Value) {
    socket.send(Message::text(event.to_string())).await.unwrap();
}

/// The next text frame, as JSON.
async fn next(socket: &mut Client) -> Value {
    loop {
        let frame = tokio::time::timeout(WAIT, socket.next())
            .await
            .expect("a frame in time")
            .expect("the socket is open")
            .expect("a frame");
        if let Message::Text(text) = frame {
            return serde_json::from_str(text.as_str()).unwrap();
        }
    }
}

/// The events of one response: up to and including its terminal one (`response.completed`, `.incomplete`,
/// `.failed`, or an `error`).
async fn response(socket: &mut Client) -> Vec<Value> {
    let mut events = Vec::new();
    loop {
        let event = next(socket).await;
        let kind = event["type"].as_str().unwrap().to_owned();
        events.push(event);
        if matches!(
            kind.as_str(),
            "response.completed" | "response.incomplete" | "response.failed" | "error"
        ) {
            return events;
        }
    }
}

fn kinds(events: &[Value]) -> Vec<&str> {
    events.iter().map(|e| e["type"].as_str().unwrap()).collect()
}

/// The close frame the server sends, after any frames still in flight.
async fn closed(socket: &mut Client) -> Option<CloseFrame> {
    loop {
        match tokio::time::timeout(WAIT, socket.next())
            .await
            .expect("a close in time")
        {
            Some(Ok(Message::Close(frame))) => return frame,
            Some(Ok(_)) => {}
            Some(Err(_)) | None => return None,
        }
    }
}

fn create(model: &str, input: &str) -> Value {
    json!({"type": "response.create", "model": model, "input": input})
}

#[tokio::test]
async fn an_upgrade_without_identity_is_a_plain_401_and_no_socket() {
    let harness = start(Options::default()).await;
    let Err(Error::Http(refused)) = open(&harness, None).await else {
        panic!("the upgrade must be refused");
    };
    assert_eq!(refused.status(), 401);
    let body: Value =
        serde_json::from_slice(refused.body().as_deref().unwrap_or_default()).unwrap();
    assert_eq!(body["error"]["code"], "missing_identity");
    assert_eq!(body["error"]["type"], "authentication_error");
}

#[tokio::test]
async fn a_create_streams_its_events_and_writes_one_usage_event() {
    let harness = start(Options::default()).await;
    let mut socket = connect(&harness).await;
    harness.stub.gate.notify_one();
    send(
        &mut socket,
        &json!({"type": "response.create", "model": "m-stream", "input": "hi", "stream": false}),
    )
    .await;
    let events = response(&mut socket).await;
    assert_eq!(
        kinds(&events),
        [
            "response.created",
            "response.output_text.delta",
            "response.completed"
        ]
    );
    assert_eq!(events[1]["delta"], "the answer");
    assert_eq!(events[2]["response"]["usage"]["input_tokens"], 1000);
    // `stream` is implicit, `type` is the frame's and goes no further, and the model is the provider's.
    let seen = harness.stub.seen.lock().await.clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].body["stream"], true);
    assert_eq!(seen[0].body["model"], "stream-model");
    assert!(seen[0].body.get("type").is_none());
    let usage = harness.usage.wait_for(1).await;
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].operation, "responses");
    assert_eq!(usage[0].account_id, "acc_test");
    assert_eq!(usage[0].prompt_tokens, 1000);
}

#[tokio::test]
async fn a_provider_that_answers_whole_still_ends_in_response_completed() {
    let harness = start(Options::default()).await;
    let mut socket = connect(&harness).await;
    send(&mut socket, &create("m-json", "hi")).await;
    let events = response(&mut socket).await;
    assert_eq!(kinds(&events), ["response.completed"]);
    assert_eq!(
        events[0]["response"]["output"][0]["content"][0]["text"],
        "the answer"
    );
    assert_eq!(harness.usage.wait_for(1).await[0].operation, "responses");
}

#[tokio::test]
async fn a_chat_completions_provider_answers_with_the_same_events() {
    let harness = start(Options {
        chat: Some(ChatFlavour::default()),
        ..Options::default()
    })
    .await;
    let mut socket = connect(&harness).await;
    harness.stub.gate.notify_one();
    send(&mut socket, &create("m-stream", "hi")).await;
    let events = response(&mut socket).await;
    let names = kinds(&events);
    assert_eq!(names.first(), Some(&"response.created"));
    assert!(names.contains(&"response.output_text.delta"), "{names:?}");
    assert_eq!(names.last(), Some(&"response.completed"));
    assert_eq!(events.last().unwrap()["response"]["status"], "completed");
    assert_eq!(harness.usage.wait_for(1).await[0].operation, "responses");
}

#[tokio::test]
async fn creates_on_one_socket_run_one_at_a_time_in_order() {
    let harness = start(Options::default()).await;
    let mut socket = connect(&harness).await;
    // The first waits at the provider's gate; the second is sent behind it.
    send(&mut socket, &create("m-stream", "first")).await;
    send(&mut socket, &create("m-json", "second")).await;
    assert_eq!(next(&mut socket).await["type"], "response.created");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        harness.stub.seen.lock().await.len(),
        1,
        "the second create waits for the first"
    );
    harness.stub.gate.notify_one();
    let first = response(&mut socket).await;
    assert_eq!(first.last().unwrap()["type"], "response.completed");
    let second = response(&mut socket).await;
    assert_eq!(kinds(&second), ["response.completed"]);
    let seen = harness.stub.seen.lock().await.clone();
    assert_eq!(seen[0].body["input"], "first");
    assert_eq!(seen[1].body["input"], "second");
    // One usage event for each response.
    let usage = harness.usage.wait_for(2).await;
    assert_eq!(usage.len(), 2);
    assert!(usage.iter().all(|u| u.operation == "responses"));
}

#[tokio::test]
async fn background_is_refused_and_the_socket_stays_usable() {
    let harness = start(Options::default()).await;
    let mut socket = connect(&harness).await;
    send(
        &mut socket,
        &json!({"type": "response.create", "model": "m-json", "input": "hi", "background": true}),
    )
    .await;
    let refused = next(&mut socket).await;
    assert_eq!(refused["type"], "error");
    assert_eq!(refused["status"], 400);
    assert_eq!(refused["error"]["code"], "background_not_supported");
    assert_eq!(refused["error"]["param"], "background");
    send(&mut socket, &create("m-json", "hi")).await;
    assert_eq!(
        response(&mut socket).await.last().unwrap()["type"],
        "response.completed"
    );
    // Nothing reached the provider for the refused frame, and nothing was metered for it.
    assert_eq!(harness.stub.seen.lock().await.len(), 1);
    assert_eq!(harness.usage.wait_for(1).await.len(), 1);
}

#[tokio::test]
async fn bad_frames_are_error_events_and_the_socket_stays_open() {
    let harness = start(Options::default()).await;
    let mut socket = connect(&harness).await;
    socket.send(Message::text("{not json")).await.unwrap();
    let event = next(&mut socket).await;
    assert_eq!(event["type"], "error");
    assert_eq!(event["error"]["code"], "invalid_json");
    socket.send(Message::text("[1, 2]")).await.unwrap();
    assert_eq!(next(&mut socket).await["error"]["code"], "invalid_json");
    socket
        .send(Message::binary(vec![1_u8, 2, 3]))
        .await
        .unwrap();
    assert_eq!(next(&mut socket).await["error"]["code"], "invalid_json");
    send(&mut socket, &json!({"type": "response.cancel"})).await;
    let event = next(&mut socket).await;
    assert_eq!(event["error"]["code"], "unknown_event_type");
    assert_eq!(event["error"]["param"], "type");
    send(&mut socket, &json!({"model": "m-json"})).await;
    assert_eq!(
        next(&mut socket).await["error"]["code"],
        "unknown_event_type"
    );
    // Still usable.
    send(&mut socket, &create("m-json", "hi")).await;
    assert_eq!(
        response(&mut socket).await.last().unwrap()["type"],
        "response.completed"
    );
    assert!(harness.stub.seen.lock().await.len() == 1);
}

#[tokio::test]
async fn a_frame_over_the_limit_is_refused_and_the_socket_closes_with_1009() {
    let harness = start(Options {
        websocket: WebsocketSettings {
            max_message_bytes: 2048,
            ..WebsocketSettings::default()
        },
        ..Options::default()
    })
    .await;
    let mut socket = connect(&harness).await;
    // A frame within the limit is served.
    send(&mut socket, &create("m-json", "hi")).await;
    assert_eq!(
        response(&mut socket).await.last().unwrap()["type"],
        "response.completed"
    );
    send(&mut socket, &create("m-json", &"x".repeat(4096))).await;
    let event = next(&mut socket).await;
    assert_eq!(event["type"], "error");
    assert_eq!(event["error"]["code"], "message_too_large");
    let frame = closed(&mut socket).await.expect("a close frame");
    assert_eq!(u16::from(frame.code), 1009);
    // The oversized frame reached no provider.
    assert_eq!(harness.stub.seen.lock().await.len(), 1);
}

#[tokio::test]
async fn an_idle_socket_closes_but_a_running_response_is_not_idle() {
    let harness = start(Options {
        websocket: WebsocketSettings {
            idle_timeout: Duration::from_millis(300),
            ..WebsocketSettings::default()
        },
        ..Options::default()
    })
    .await;
    // A response that takes longer than the idle timeout keeps the socket open.
    let mut socket = connect(&harness).await;
    send(&mut socket, &create("m-stream", "hi")).await;
    assert_eq!(next(&mut socket).await["type"], "response.created");
    tokio::time::sleep(Duration::from_millis(900)).await;
    harness.stub.gate.notify_one();
    assert_eq!(
        response(&mut socket).await.last().unwrap()["type"],
        "response.completed"
    );
    // After it, with no frame, the socket closes.
    let frame = closed(&mut socket).await.expect("a close frame");
    assert_eq!(u16::from(frame.code), 1000);
    // A socket that never sent a frame closes too.
    let mut quiet = connect(&harness).await;
    assert!(closed(&mut quiet).await.is_some());
}

#[tokio::test]
async fn a_socket_lives_only_so_long() {
    let harness = start(Options {
        websocket: WebsocketSettings {
            max_lifetime: Duration::from_millis(300),
            ..WebsocketSettings::default()
        },
        ..Options::default()
    })
    .await;
    let mut socket = connect(&harness).await;
    let event = next(&mut socket).await;
    assert_eq!(event["type"], "error");
    assert_eq!(event["error"]["code"], "websocket_connection_limit_reached");
    assert!(closed(&mut socket).await.is_some());
}

#[tokio::test]
async fn refusals_before_and_while_calling_are_error_events_and_the_socket_stays_open() {
    let harness = start(Options::default()).await;
    let mut socket = connect(&harness).await;
    send(&mut socket, &create("m-nope", "hi")).await;
    let event = next(&mut socket).await;
    assert_eq!(event["type"], "error");
    assert_eq!(event["status"], 404);
    assert_eq!(event["error"]["code"], "model_not_found");
    assert_eq!(event["error"]["param"], "model");
    send(
        &mut socket,
        &json!({"type": "response.create", "input": "hi"}),
    )
    .await;
    assert_eq!(next(&mut socket).await["error"]["code"], "invalid_request");
    // The provider fails the call (a 429): its status and message come through.
    send(&mut socket, &create("m-fail", "hi")).await;
    let event = next(&mut socket).await;
    assert_eq!(event["type"], "error");
    assert_eq!(event["status"], 429);
    assert_eq!(event["error"]["message"], "slow down");
    // Still usable, and nothing was metered for the refusals.
    send(&mut socket, &create("m-json", "hi")).await;
    assert_eq!(
        response(&mut socket).await.last().unwrap()["type"],
        "response.completed"
    );
    assert_eq!(harness.usage.wait_for(1).await.len(), 1);
}

#[tokio::test]
async fn a_spent_balance_is_an_error_event_and_nothing_is_called() {
    let harness = start(Options {
        budget: Some((
            BudgetMode::Enforce,
            Arc::new(FixedBudget(Ok(BudgetDecision::Exhausted))),
        )),
        ..Options::default()
    })
    .await;
    let mut socket = connect(&harness).await;
    send(&mut socket, &create("m-json", "hi")).await;
    let event = next(&mut socket).await;
    assert_eq!(event["status"], 402);
    assert_eq!(event["error"]["code"], "budget_exhausted");
    assert!(harness.stub.seen.lock().await.is_empty());
    assert!(harness.usage.events().await.is_empty());
}

#[tokio::test]
async fn previous_response_id_reads_the_sockets_own_memory_when_nothing_is_stored() {
    let harness = start(Options::default()).await;
    let mut socket = connect(&harness).await;
    send(
        &mut socket,
        &json!({"type": "response.create", "model": "m-json", "input": "hello", "store": false}),
    )
    .await;
    let first = response(&mut socket).await;
    let id = first[0]["response"]["id"].as_str().unwrap().to_owned();
    send(
        &mut socket,
        &json!({"type": "response.create", "model": "m-json", "input": "again",
            "store": false, "previous_response_id": id}),
    )
    .await;
    assert_eq!(
        response(&mut socket).await.last().unwrap()["type"],
        "response.completed"
    );
    let seen = harness.stub.seen.lock().await.clone();
    let second = &seen[1].body;
    assert!(
        second.get("previous_response_id").is_none(),
        "emulated here"
    );
    let items = second["input"].as_array().unwrap();
    assert_eq!(items.len(), 3, "{items:?}");
    assert_eq!(items[0], json!({"role": "user", "content": "hello"}));
    assert_eq!(items[1]["type"], "message");
    assert_eq!(items[1]["content"][0]["text"], "the answer");
    assert_eq!(items[2], json!({"role": "user", "content": "again"}));
    assert_eq!(harness.usage.wait_for(2).await.len(), 2);

    // An id this socket does not hold goes upstream as `POST` sends it, and another socket has no memory of
    // this one's responses, whoever it is.
    let mut other = open(&harness, Some("acc_other")).await.unwrap();
    send(
        &mut other,
        &json!({"type": "response.create", "model": "m-json", "input": "x", "previous_response_id": id}),
    )
    .await;
    response(&mut other).await;
    let seen = harness.stub.seen.lock().await.clone();
    assert_eq!(seen[2].body["previous_response_id"], id);
    assert_eq!(seen[2].body["input"], "x");
}

#[tokio::test]
async fn the_client_leaving_cuts_the_response_and_the_gateway_goes_on() {
    let harness = start(Options::default()).await;
    let mut socket = connect(&harness).await;
    send(&mut socket, &create("m-stream", "hi")).await;
    assert_eq!(next(&mut socket).await["type"], "response.created");
    drop(socket);
    tokio::time::sleep(Duration::from_millis(300)).await;
    // A new socket works.
    let mut again = connect(&harness).await;
    send(&mut again, &create("m-json", "hi")).await;
    assert_eq!(
        response(&mut again).await.last().unwrap()["type"],
        "response.completed"
    );
}

/// The value of a counter, by its `reason` label (or `""` for none).
fn counts(exporter: &InMemoryMetricExporter, name: &str) -> Vec<(String, u64)> {
    // Each flush exports the running total again: the latest is the largest.
    let mut points = std::collections::BTreeMap::<String, u64>::new();
    for resource in exporter.get_finished_metrics().unwrap() {
        for scope in resource.scope_metrics() {
            for metric in scope.metrics() {
                if metric.name() != name {
                    continue;
                }
                if let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() {
                    for point in sum.data_points() {
                        let reason = point
                            .attributes()
                            .find(|kv| kv.key.as_str() == "reason")
                            .map(|kv| kv.value.to_string())
                            .unwrap_or_default();
                        let held = points.entry(reason).or_default();
                        *held = (*held).max(point.value());
                    }
                }
            }
        }
    }
    points.into_iter().collect()
}

#[tokio::test]
async fn sockets_and_refused_frames_are_counted_without_their_content() {
    let exporter = InMemoryMetricExporter::default();
    let pipelines = Pipelines::with_exporters(
        "test",
        InMemorySpanExporter::default(),
        exporter.clone(),
        InMemoryLogExporter::default(),
    );
    let harness = start(Options {
        pipelines: Some(pipelines),
        ..Options::default()
    })
    .await;
    let mut socket = connect(&harness).await;
    socket
        .send(Message::text("{secret-not-json"))
        .await
        .unwrap();
    assert_eq!(next(&mut socket).await["error"]["code"], "invalid_json");
    socket.close(None).await.unwrap();
    drop(socket);
    // The close is counted from the gateway's task: wait for it.
    let mut closed = Vec::new();
    for _ in 0..100 {
        harness.pipelines.flush();
        closed = counts(&exporter, "llm_websocket_closed_total");
        if !closed.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(closed, [("client".to_owned(), 1)]);
    assert_eq!(
        counts(&exporter, "llm_websocket_opened_total"),
        [(String::new(), 1)]
    );
    assert_eq!(
        counts(&exporter, "llm_websocket_frames_refused_total"),
        [("invalid_json".to_owned(), 1)]
    );
}

#[tokio::test]
async fn background_that_is_not_a_boolean_is_refused_on_the_socket_too() {
    let harness = start(Options::default()).await;
    let mut socket = connect(&harness).await;
    for value in [json!("true"), json!(1), json!({})] {
        send(
            &mut socket,
            &json!({"type": "response.create", "model": "m-json", "input": "hi", "background": value}),
        )
        .await;
        let refused = next(&mut socket).await;
        assert_eq!(refused["type"], "error");
        assert_eq!(refused["status"], 400);
        assert_eq!(refused["error"]["param"], "background");
    }
    assert!(harness.stub.seen.lock().await.is_empty());
}

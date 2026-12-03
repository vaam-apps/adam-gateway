//! The Responses WebSocket mode and the response store (ADR-AG-0001, ADR-AG-0002): with a store configured, a socket's
//! `previous_response_id` takes the store's path, as a `POST` create does, so a response made by `POST` can be continued
//! over a socket. A `store: false` response is not in the store: the socket's own memory carries it. The memory store
//! and the stub provider stand in for Redis and the model.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use adam_gateway::catalogue::ModelEntry;
use adam_gateway::store::{DEFAULT_RETENTION, MemoryResponseStore};
use common::{Harness, Options, entry, start};
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

const WAIT: Duration = Duration::from_secs(10);
const RESPONSES: &str = "/openai/v1/responses";

fn models() -> Vec<ModelEntry> {
    vec![entry("m-json", "json-model", &["text"])]
}

async fn gateway() -> Harness {
    start(Options {
        responses: Some(Arc::new(MemoryResponseStore::new(DEFAULT_RETENTION))),
        models: Some(models()),
        ..Options::default()
    })
    .await
}

/// A socket on `{openai}/responses`, as `account`.
async fn connect(harness: &Harness, account: &str) -> Client {
    let url = format!("{}{RESPONSES}", harness.base.replacen("http", "ws", 1));
    let mut request = url.into_client_request().unwrap();
    let headers = request.headers_mut();
    headers.insert("x-edge-verified", "1".parse().unwrap());
    headers.insert("x-account-id", account.parse().unwrap());
    headers.insert("x-edge-kind", "phone".parse().unwrap());
    connect_async(request).await.unwrap().0
}

/// One `response.create` and the events of its answer, up to its terminal one.
async fn ask(socket: &mut Client, event: &Value) -> Vec<Value> {
    socket.send(Message::text(event.to_string())).await.unwrap();
    let mut events = Vec::new();
    loop {
        let frame = tokio::time::timeout(WAIT, socket.next())
            .await
            .expect("a frame in time")
            .expect("the socket is open")
            .expect("a frame");
        let Message::Text(text) = frame else { continue };
        let event: Value = serde_json::from_str(text.as_str()).unwrap();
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

fn call(
    harness: &Harness,
    method: reqwest::Method,
    path: &str,
    account: &str,
) -> reqwest::RequestBuilder {
    harness
        .client
        .request(method, format!("{}{path}", harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", account)
        .header("x-edge-kind", "phone")
}

/// `POST` a create as `account`.
async fn post(harness: &Harness, account: &str, body: &Value) -> Value {
    call(harness, reqwest::Method::POST, RESPONSES, account)
        .json(body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

/// The status of a retrieve. The store is written from a task after an answer ends, so a wanted response is waited for
/// (up to two seconds); an unwanted one is checked after the usage event is in and the write would have landed.
async fn retrieve_status(harness: &Harness, account: &str, id: &str, wanted: bool) -> u16 {
    for _ in 0..200 {
        let status = call(
            harness,
            reqwest::Method::GET,
            &format!("{RESPONSES}/{id}"),
            account,
        )
        .send()
        .await
        .unwrap()
        .status()
        .as_u16();
        if status == 200 || !wanted {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    404
}

#[tokio::test]
async fn a_response_made_by_post_is_continued_over_the_socket_from_the_store() {
    let harness = gateway().await;
    let made = post(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hello", "metadata": {"stub_id": "resp_post"}}),
    )
    .await;
    assert_eq!(made["id"], "resp_post");
    assert_eq!(
        retrieve_status(&harness, "acc_a", "resp_post", true).await,
        200
    );

    let mut socket = connect(&harness, "acc_a").await;
    let events = ask(
        &mut socket,
        &json!({"type": "response.create", "model": "m-json", "input": "and then?",
            "previous_response_id": "resp_post", "metadata": {"stub_id": "resp_ws"}}),
    )
    .await;
    assert_eq!(events.last().unwrap()["type"], "response.completed");

    // The provider got the history in `input` and never the id: the store's emulation, as for a `POST`.
    let seen = harness.stub.seen.lock().await.clone();
    let upstream = &seen[1].body;
    assert!(upstream.get("previous_response_id").is_none(), "{upstream}");
    let items = upstream["input"].as_array().unwrap();
    assert_eq!(items.len(), 3, "{items:?}");
    assert_eq!(items[0]["role"], "user");
    assert_eq!(items[0]["content"][0]["text"], "hello");
    assert_eq!(items[1]["content"][0]["text"], "the answer");
    assert_eq!(items[2]["content"][0]["text"], "and then?");

    // The socket's answer is stored as a `POST`'s is, and holds only the new input.
    assert_eq!(
        retrieve_status(&harness, "acc_a", "resp_ws", true).await,
        200
    );
    let listed: Value = call(
        &harness,
        reqwest::Method::GET,
        &format!("{RESPONSES}/resp_ws/input_items?order=asc"),
        "acc_a",
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    let texts: Vec<_> = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["content"][0]["text"].as_str().unwrap_or("").to_owned())
        .collect();
    assert_eq!(texts, ["and then?"], "{listed}");
    assert_eq!(harness.usage.wait_for(2).await.len(), 2);
}

#[tokio::test]
async fn another_accounts_id_over_the_socket_is_response_not_found_and_reaches_no_provider() {
    let harness = gateway().await;
    post(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "private", "metadata": {"stub_id": "resp_mine"}}),
    )
    .await;
    assert_eq!(
        retrieve_status(&harness, "acc_a", "resp_mine", true).await,
        200
    );
    let calls = harness.stub.seen.lock().await.len();

    let mut socket = connect(&harness, "acc_b").await;
    for id in ["resp_mine", "resp_never_made"] {
        let events = ask(
            &mut socket,
            &json!({"type": "response.create", "model": "m-json", "input": "x", "previous_response_id": id}),
        )
        .await;
        let error = events.last().unwrap();
        assert_eq!(error["type"], "error", "{error}");
        assert_eq!(error["status"], 404);
        assert_eq!(error["error"]["code"], "response_not_found");
        assert_eq!(error["error"]["type"], "invalid_request_error");
    }
    // The socket stays open, and nothing was sent upstream or metered for the refusals.
    assert_eq!(harness.stub.seen.lock().await.len(), calls);
    assert_eq!(harness.usage.events().await.len(), 1);
}

#[tokio::test]
async fn a_store_false_response_is_not_stored_and_the_socket_remembers_it() {
    let harness = gateway().await;
    let mut socket = connect(&harness, "acc_a").await;
    let first = ask(
        &mut socket,
        &json!({"type": "response.create", "model": "m-json", "input": "secret", "store": false,
            "metadata": {"stub_id": "resp_local"}}),
    )
    .await;
    assert_eq!(first.last().unwrap()["response"]["id"], "resp_local");
    harness.usage.wait_for(1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        retrieve_status(&harness, "acc_a", "resp_local", false).await,
        404
    );

    // The same socket continues from it, though the store has never seen it.
    let second = ask(
        &mut socket,
        &json!({"type": "response.create", "model": "m-json", "input": "again", "store": false,
            "previous_response_id": "resp_local", "metadata": {"stub_id": "resp_local_2"}}),
    )
    .await;
    assert_eq!(second.last().unwrap()["type"], "response.completed");
    let seen = harness.stub.seen.lock().await.clone();
    let upstream = &seen[1].body;
    assert!(upstream.get("previous_response_id").is_none());
    assert_eq!(upstream["input"].as_array().unwrap().len(), 3, "{upstream}");

    // A third create continues the chain, though the second is not stored either.
    let third = ask(
        &mut socket,
        &json!({"type": "response.create", "model": "m-json", "input": "once more", "store": false,
            "previous_response_id": "resp_local_2"}),
    )
    .await;
    assert_eq!(third.last().unwrap()["type"], "response.completed");
    let seen = harness.stub.seen.lock().await.clone();
    assert_eq!(seen[2].body["input"].as_array().unwrap().len(), 5);

    // Another socket has no memory of it, and the store has none either: 404.
    let mut other = connect(&harness, "acc_a").await;
    let events = ask(
        &mut other,
        &json!({"type": "response.create", "model": "m-json", "input": "x", "previous_response_id": "resp_local"}),
    )
    .await;
    assert_eq!(
        events.last().unwrap()["error"]["code"],
        "response_not_found"
    );
}

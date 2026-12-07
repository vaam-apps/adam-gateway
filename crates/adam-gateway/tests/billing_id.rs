//! The `billing_id` of a call (the owner's decision of 2026-12-06): the id the gateway debits a call under, in the `usage` of the
//! answer of each front door, so a client can look up what the ledger billed (`<billing_id>:<meter>`). A call that is not metered
//! or not debited has none, and the field is left out, never `null`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use adam_billing::{FakeBilling, MeteredUsage};
use adam_gateway::catalogue::ModelEntry;
use adam_gateway::chat::ChatFlavour;
use adam_gateway::debit::{DebitQueue, DebitSettings, DebitingSink};
use adam_gateway::store::{DEFAULT_RETENTION, MemoryResponseStore};
use adam_gateway::telemetry::Pipelines;
use adam_gateway::testkit::MemoryUsageSink;
use common::{Harness, Options, entry, start};
use futures_util::{SinkExt as _, StreamExt as _};
use opentelemetry_sdk::logs::InMemoryLogExporter;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use serde_json::{Value, json};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

const RESPONSES: &str = "/openai/v1/responses";
const CHAT: &str = "/openai/v1/chat/completions";
const MESSAGES: &str = "/anthropic/v1/messages";

struct World {
    harness: Harness,
    billing: Arc<FakeBilling>,
    log: Arc<MemoryUsageSink>,
}

fn models() -> Vec<ModelEntry> {
    vec![
        entry("m-json", "json-model", &["text"]),
        entry("m-stream", "stream-model", &["text"]),
        entry("m-fail", "fail-model", &["text"]),
    ]
}

/// A gateway whose usage goes to the debit queue, as in production with `budget.treasury.debit`, and to a store.
async fn debiting() -> World {
    debiting_over(Options::default()).await
}

/// The same, over the upstream `options` names.
async fn debiting_over(options: Options) -> World {
    let pipelines = Pipelines::with_exporters(
        "test",
        InMemorySpanExporter::default(),
        InMemoryMetricExporter::default(),
        InMemoryLogExporter::default(),
    );
    let billing = Arc::new(FakeBilling::new());
    let settings = DebitSettings {
        initial_backoff: Duration::from_millis(20),
        max_backoff: Duration::from_millis(40),
        ..DebitSettings::default()
    };
    let queue = DebitQueue::spawn(billing.clone(), settings, pipelines.telemetry());
    let log = Arc::new(MemoryUsageSink::default());
    let harness = start(Options {
        usage: Some(Arc::new(DebitingSink::new(log.clone(), queue))),
        pipelines: Some(pipelines),
        responses: Some(Arc::new(MemoryResponseStore::new(DEFAULT_RETENTION))),
        models: Some(models()),
        ..options
    })
    .await;
    World {
        harness,
        billing,
        log,
    }
}

/// A gateway that only logs usage: nothing is debited.
async fn logging() -> Harness {
    start(Options {
        models: Some(models()),
        ..Options::default()
    })
    .await
}

impl World {
    async fn wait_recorded(&self, count: usize) -> Vec<MeteredUsage> {
        for _ in 0..300 {
            let recorded = self.billing.recorded().await;
            if recorded.len() >= count {
                return recorded;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.billing.recorded().await
    }

    /// The debit of the `n`th call (counting from 1) has the meters `<billing_id>:<meter>`, and the usage record has the same
    /// `event_id`.
    async fn assert_debited_under(&self, billing_id: &str, n: usize) {
        let log = self.log.wait_for(n).await;
        let event = log.iter().find(|e| e.event_id == billing_id);
        assert!(
            event.is_some(),
            "no usage event has the event_id {billing_id}: {log:?}"
        );
        let recorded = self.wait_recorded(3 * n).await;
        let ours: Vec<&MeteredUsage> = recorded
            .iter()
            .filter(|m| m.event_id.starts_with(&format!("{billing_id}:")))
            .collect();
        let mut meters: Vec<&str> = ours.iter().map(|m| m.meter.as_str()).collect();
        meters.sort_unstable();
        assert_eq!(
            meters,
            ["tokens.cached", "tokens.input", "tokens.output"],
            "{recorded:?}"
        );
        for m in ours {
            let suffix = m.event_id.strip_prefix(&format!("{billing_id}:")).unwrap();
            assert!(["input", "cached", "output"].contains(&suffix), "{m:?}");
        }
    }
}

/// The `data` of each event of an SSE body, as JSON.
fn events(body: &str) -> Vec<Value> {
    body.split("\n\n")
        .filter_map(|block| {
            let data: Vec<&str> = block
                .lines()
                .filter_map(|l| l.strip_prefix("data: "))
                .collect();
            let data = data.join("\n");
            serde_json::from_str(&data).ok()
        })
        .collect()
}

fn billing_id(usage: &Value) -> String {
    let id = usage["billing_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no billing_id in {usage}"))
        .to_owned();
    common::assert_billing_id_form(&id);
    id
}

async fn text(response: reqwest::Response) -> (u16, String) {
    let status = response.status().as_u16();
    (status, response.text().await.unwrap())
}

#[tokio::test]
async fn a_whole_responses_answer_names_the_id_its_debit_goes_under() {
    let w = debiting().await;
    let (status, body) = text(
        w.harness
            .post(RESPONSES, &json!({"model": "m-json", "input": "hi"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    let body: Value = serde_json::from_str(&body).unwrap();
    let id = billing_id(&body["usage"]);
    // The usage's own counts are untouched.
    assert_eq!(body["usage"]["input_tokens"], 1000);
    assert_eq!(body["usage"]["output_tokens"], 500);
    w.assert_debited_under(&id, 1).await;
}

#[tokio::test]
async fn a_streamed_responses_answer_has_it_in_its_last_event_only() {
    let w = debiting().await;
    w.harness.stub.gate.notify_one();
    let (status, body) = text(
        w.harness
            .post(
                RESPONSES,
                &json!({"model": "m-stream", "input": "hi", "stream": true}),
            )
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    let events = events(&body);
    let last = events.last().unwrap();
    assert_eq!(last["type"], "response.completed");
    let id = billing_id(&last["response"]["usage"]);
    assert_eq!(last["response"]["usage"]["input_tokens"], 1000);
    for earlier in &events[..events.len() - 1] {
        assert!(
            !earlier.to_string().contains("billing_id"),
            "an event before the last has it: {earlier}"
        );
    }
    w.assert_debited_under(&id, 1).await;
}

#[tokio::test]
async fn a_stored_response_keeps_it_and_a_later_read_gives_the_same_value() {
    let w = debiting().await;
    w.harness.stub.gate.notify_one();
    let whole: Value = w
        .harness
        .post(
            RESPONSES,
            &json!({"model": "m-json", "input": "hi", "metadata": {"stub_id": "resp_whole"}}),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let streamed = text(
        w.harness
            .post(
                RESPONSES,
                &json!({"model": "m-stream", "input": "hi", "stream": true,
                    "metadata": {"stub_id": "resp_streamed"}}),
            )
            .send()
            .await
            .unwrap(),
    )
    .await
    .1;
    let streamed_id = billing_id(&events(&streamed).last().unwrap()["response"]["usage"]);
    let whole_id = billing_id(&whole["usage"]);
    assert_ne!(whole_id, streamed_id, "each call has its own id");
    for (stored, expected) in [("resp_whole", &whole_id), ("resp_streamed", &streamed_id)] {
        let mut read = None;
        for _ in 0..200 {
            let response = w
                .harness
                .client
                .get(format!("{}{RESPONSES}/{stored}", w.harness.base))
                .header("x-edge-verified", "1")
                .header("x-account-id", "acc_test")
                .header("x-edge-kind", "phone")
                .send()
                .await
                .unwrap();
            if response.status() == 200 {
                read = Some(response.json::<Value>().await.unwrap());
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let read = read.unwrap_or_else(|| panic!("{stored} was not stored"));
        assert_eq!(billing_id(&read["usage"]), *expected, "{stored}");
    }
}

#[tokio::test]
async fn a_background_response_keeps_it() {
    let w = debiting().await;
    let created: Value = w
        .harness
        .post(
            RESPONSES,
            &json!({"model": "m-json", "input": "hi", "background": true}),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["id"].as_str().unwrap().to_owned();
    let mut done = None;
    for _ in 0..300 {
        let read: Value = w
            .harness
            .client
            .get(format!("{}{RESPONSES}/{id}", w.harness.base))
            .header("x-edge-verified", "1")
            .header("x-account-id", "acc_test")
            .header("x-edge-kind", "phone")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if read["status"] == "completed" {
            done = Some(read);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let done = done.expect("the background response completed");
    let billing = billing_id(&done["usage"]);
    w.assert_debited_under(&billing, 1).await;
}

#[tokio::test]
async fn the_websocket_mode_has_it_in_the_last_event() {
    let w = debiting().await;
    let url = format!("{}{RESPONSES}", w.harness.base.replacen("http", "ws", 1));
    let mut request = url.into_client_request().unwrap();
    let headers = request.headers_mut();
    headers.insert("x-edge-verified", "1".parse().unwrap());
    headers.insert("x-account-id", "acc_test".parse().unwrap());
    headers.insert("x-edge-kind", "phone".parse().unwrap());
    let (mut socket, _) = connect_async(request).await.unwrap();
    w.harness.stub.gate.notify_one();
    socket
        .send(Message::text(
            json!({"type": "response.create", "model": "m-stream", "input": "hi"}).to_string(),
        ))
        .await
        .unwrap();
    let last = loop {
        let frame = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await
            .expect("a frame in time")
            .expect("the socket is open")
            .expect("a frame");
        if let Message::Text(text) = frame {
            let event: Value = serde_json::from_str(text.as_str()).unwrap();
            if event["type"] == "response.completed" {
                break event;
            }
            assert!(!event.to_string().contains("billing_id"), "{event}");
        }
    };
    let id = billing_id(&last["response"]["usage"]);
    w.assert_debited_under(&id, 1).await;
}

#[tokio::test]
async fn chat_completions_has_it_in_the_usage_whole_and_streamed() {
    let w = debiting().await;
    let whole: Value = w
        .harness
        .post(
            CHAT,
            &json!({"model": "m-json", "messages": [{"role": "user", "content": "hi"}]}),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let whole_id = billing_id(&whole["usage"]);
    assert_eq!(whole["usage"]["prompt_tokens"], 1000);
    w.assert_debited_under(&whole_id, 1).await;

    w.harness.stub.gate.notify_one();
    let (status, body) = text(
        w.harness
            .post(
                CHAT,
                &json!({"model": "m-stream", "stream": true, "stream_options": {"include_usage": true},
                    "messages": [{"role": "user", "content": "hi"}]}),
            )
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    let chunks = events(&body);
    let last = chunks.last().unwrap();
    assert_eq!(last["choices"], json!([]));
    let streamed_id = billing_id(&last["usage"]);
    assert_ne!(whole_id, streamed_id);
    for earlier in &chunks[..chunks.len() - 1] {
        assert!(!earlier.to_string().contains("billing_id"), "{earlier}");
    }
    w.assert_debited_under(&streamed_id, 2).await;
}

#[tokio::test]
async fn a_chat_stream_that_did_not_ask_for_usage_has_none_to_put_it_in() {
    let w = debiting().await;
    w.harness.stub.gate.notify_one();
    let (_, body) = text(
        w.harness
            .post(
                CHAT,
                &json!({"model": "m-stream", "stream": true,
                    "messages": [{"role": "user", "content": "hi"}]}),
            )
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert!(!body.contains("billing_id"), "{body}");
    assert!(!body.contains("prompt_tokens\":1"), "{body}");
}

#[tokio::test]
async fn messages_has_it_in_the_usage_whole_and_in_the_last_message_delta() {
    let w = debiting().await;
    let whole: Value = w
        .harness
        .post(
            MESSAGES,
            &json!({"model": "m-json", "max_tokens": 64,
                "messages": [{"role": "user", "content": "hi"}]}),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let whole_id = billing_id(&whole["usage"]);
    assert_eq!(whole["usage"]["output_tokens"], 500);
    w.assert_debited_under(&whole_id, 1).await;

    w.harness.stub.gate.notify_one();
    let (status, body) = text(
        w.harness
            .post(
                MESSAGES,
                &json!({"model": "m-stream", "max_tokens": 64, "stream": true,
                    "messages": [{"role": "user", "content": "hi"}]}),
            )
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    let all = events(&body);
    let delta = all
        .iter()
        .find(|e| e["type"] == "message_delta")
        .expect("a message_delta");
    let streamed_id = billing_id(&delta["usage"]);
    assert_ne!(whole_id, streamed_id);
    assert_eq!(all.last().unwrap()["type"], "message_stop");
    for event in all.iter().filter(|e| e["type"] != "message_delta") {
        assert!(!event.to_string().contains("billing_id"), "{event}");
    }
    w.assert_debited_under(&streamed_id, 2).await;
}

#[tokio::test]
async fn a_call_that_is_not_debited_has_none_on_any_front_door() {
    // The usage is logged, and nothing is debited: there is no ledger event to look up.
    let harness = logging().await;
    harness.stub.gate.notify_one();
    let whole = text(
        harness
            .post(RESPONSES, &json!({"model": "m-json", "input": "hi"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    harness.stub.gate.notify_one();
    let streamed = text(
        harness
            .post(
                RESPONSES,
                &json!({"model": "m-stream", "input": "hi", "stream": true}),
            )
            .send()
            .await
            .unwrap(),
    )
    .await;
    harness.stub.gate.notify_one();
    let chat = text(
        harness
            .post(
                CHAT,
                &json!({"model": "m-json", "messages": [{"role": "user", "content": "hi"}]}),
            )
            .send()
            .await
            .unwrap(),
    )
    .await;
    let messages = text(
        harness
            .post(
                MESSAGES,
                &json!({"model": "m-json", "max_tokens": 64,
                    "messages": [{"role": "user", "content": "hi"}]}),
            )
            .send()
            .await
            .unwrap(),
    )
    .await;
    for (status, body) in [&whole, &streamed, &chat, &messages] {
        assert_eq!(*status, 200, "{body}");
        // Not the key, with a value or with `null`.
        assert!(!body.contains("billing_id"), "{body}");
    }
    // They were metered all the same: the usage log has them.
    assert_eq!(harness.usage.wait_for(4).await.len(), 4);
}

#[tokio::test]
async fn a_provider_error_is_not_metered_and_has_none() {
    let w = debiting().await;
    let (status, body) = text(
        w.harness
            .post(RESPONSES, &json!({"model": "m-fail", "input": "hi"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_ne!(status, 200);
    assert!(!body.contains("billing_id"), "{body}");
    for path in [CHAT, MESSAGES] {
        let body = if path == CHAT {
            json!({"model": "m-fail", "messages": [{"role": "user", "content": "hi"}]})
        } else {
            json!({"model": "m-fail", "max_tokens": 8, "messages": [{"role": "user", "content": "hi"}]})
        };
        let (status, text) = text(w.harness.post(path, &body).send().await.unwrap()).await;
        assert_ne!(status, 200);
        assert!(!text.contains("billing_id"), "{text}");
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(w.billing.recorded().await.is_empty());
}

#[tokio::test]
async fn a_translated_upstream_streams_it_the_same_way() {
    // The provider speaks Chat Completions: the gateway renders the Responses events itself.
    let w = debiting_over(Options {
        chat: Some(ChatFlavour::default()),
        ..Options::default()
    })
    .await;
    w.harness.stub.gate.notify_one();
    let (status, body) = text(
        w.harness
            .post(
                RESPONSES,
                &json!({"model": "m-stream", "input": "hi", "stream": true}),
            )
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    let events = events(&body);
    let last = events.last().unwrap();
    assert_eq!(last["type"], "response.completed");
    let id = billing_id(&last["response"]["usage"]);
    w.assert_debited_under(&id, 1).await;
}

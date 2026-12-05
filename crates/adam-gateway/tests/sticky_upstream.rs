//! A conversation stays on one upstream (ADR-AG-0006): a model that several providers serve sends every turn of one
//! conversation to the same upstream, through each front door, and a create that continues a stored response goes back to
//! the upstream that served it. The stub provider stands in for every upstream: each upstream is one of its model names.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use adam_gateway::catalogue::{ModelEntry, Upstream};
use adam_gateway::provider::ResponsesEndpoint;
use adam_gateway::store::{DEFAULT_RETENTION, MemoryResponseStore, ResponseStore, StoredResponse};
use adam_gateway::telemetry::Pipelines;
use common::{Harness, Options, entry, start};
use opentelemetry_sdk::logs::InMemoryLogExporter;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
use opentelemetry_sdk::trace::InMemorySpanExporter;
use serde_json::{Value, json};

const RESPONSES: &str = "/openai/v1/responses";
const CHAT: &str = "/openai/v1/chat/completions";
const MESSAGES: &str = "/anthropic/v1/messages";
const MODEL: &str = "m-shared";
/// The upstreams: three of the stub's JSON models, on the one stub provider.
const UPSTREAMS: [&str; 3] = ["json-a", "json-b", "json-c"];

struct Shared {
    harness: Harness,
    store: Arc<MemoryResponseStore>,
    metrics: InMemoryMetricExporter,
}

async fn shared() -> Shared {
    let store = Arc::new(MemoryResponseStore::new(DEFAULT_RETENTION));
    let metrics = InMemoryMetricExporter::default();
    let pipelines = Pipelines::with_exporters(
        "test",
        InMemorySpanExporter::default(),
        metrics.clone(),
        InMemoryLogExporter::default(),
    );
    let models: Vec<ModelEntry> = vec![entry(MODEL, UPSTREAMS[0], &["text"])];
    let upstreams = UPSTREAMS
        .iter()
        .zip([40, 30, 30])
        .map(|(model, weight)| Upstream {
            provider: "stub".to_owned(),
            provider_model: (*model).to_owned(),
            weight,
        })
        .collect();
    let harness = start(Options {
        models: Some(models),
        upstreams: BTreeMap::from([(MODEL.to_owned(), upstreams)]),
        responses: Some(store.clone()),
        pipelines: Some(pipelines),
        supports: vec![ResponsesEndpoint::InputTokens],
        ..Options::default()
    })
    .await;
    Shared {
        harness,
        store,
        metrics,
    }
}

/// The provider model of every call the stub has seen since the last look, and forget them.
async fn served(harness: &Harness) -> Vec<String> {
    let mut seen = harness.stub.seen.lock().await;
    seen.drain(..)
        .map(|s| s.body["model"].as_str().unwrap_or("").to_owned())
        .collect()
}

/// Post `body` to `path` and expect a 200; the provider model it went to.
async fn landed(harness: &Harness, path: &str, body: &Value) -> String {
    let response = harness.post(path, body).send().await.unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, 200, "{text}");
    let served = served(harness).await;
    assert_eq!(served.len(), 1, "one call upstream: {served:?}");
    served.into_iter().next().unwrap()
}

/// `llm_upstream_pick_total` by (model, provider, reason).
fn picks(shared: &Shared) -> BTreeMap<(String, String, String), u64> {
    shared.harness.pipelines.flush();
    let mut points = BTreeMap::new();
    for resource in shared.metrics.get_finished_metrics().unwrap() {
        for scope in resource.scope_metrics() {
            for metric in scope.metrics() {
                if metric.name() != "llm_upstream_pick_total" {
                    continue;
                }
                if let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() {
                    for point in sum.data_points() {
                        let attrs: BTreeMap<String, String> = point
                            .attributes()
                            .map(|kv| (kv.key.to_string(), kv.value.to_string()))
                            .collect();
                        assert_eq!(
                            attrs.keys().map(String::as_str).collect::<Vec<_>>(),
                            ["model", "provider", "reason"],
                            "no other label"
                        );
                        points.insert(
                            (
                                attrs["model"].clone(),
                                attrs["provider"].clone(),
                                attrs["reason"].clone(),
                            ),
                            point.value(),
                        );
                    }
                }
            }
        }
    }
    points
}

fn reasons(shared: &Shared) -> BTreeMap<String, u64> {
    let mut by_reason = BTreeMap::new();
    for ((model, provider, reason), count) in picks(shared) {
        assert_eq!((model.as_str(), provider.as_str()), (MODEL, "stub"));
        *by_reason.entry(reason).or_default() += count;
    }
    by_reason
}

#[tokio::test]
async fn every_turn_of_a_responses_conversation_lands_on_one_upstream() {
    let shared = shared().await;
    let harness = &shared.harness;
    let mut used = BTreeSet::new();
    for n in 0..24 {
        let hello = format!("hello number {n}");
        let mut history = vec![json!({"role": "user", "content": hello})];
        let first = landed(
            harness,
            RESPONSES,
            &json!({"model": MODEL, "store": false, "instructions": "be brief", "input": hello}),
        )
        .await;
        used.insert(first.clone());
        for turn in 0..3 {
            history.push(json!({"type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "the answer"}]}));
            history.push(json!({"role": "user", "content": format!("turn {turn}")}));
            let next = landed(
                harness,
                RESPONSES,
                &json!({"model": MODEL, "store": false, "instructions": "be brief", "input": history}),
            )
            .await;
            assert_eq!(next, first, "conversation {n}, turn {turn}");
        }
    }
    // Different conversations spread over the upstreams.
    assert_eq!(used.len(), UPSTREAMS.len(), "{used:?}");
    assert_eq!(
        reasons(&shared),
        BTreeMap::from([("conversation".to_owned(), 24 * 4)])
    );
}

#[tokio::test]
async fn every_turn_of_a_chat_completions_conversation_lands_on_one_upstream() {
    let shared = shared().await;
    let harness = &shared.harness;
    let mut used = BTreeSet::new();
    for n in 0..24 {
        let mut messages = vec![
            json!({"role": "system", "content": "be brief"}),
            json!({"role": "user", "content": format!("hello number {n}")}),
        ];
        let first = landed(
            harness,
            CHAT,
            &json!({"model": MODEL, "messages": messages}),
        )
        .await;
        used.insert(first.clone());
        for turn in 0..3 {
            messages.push(json!({"role": "assistant", "content": "the answer"}));
            messages.push(json!({"role": "user", "content": [{"type": "text", "text": format!("turn {turn}")}]}));
            let next = landed(
                harness,
                CHAT,
                &json!({"model": MODEL, "messages": messages}),
            )
            .await;
            assert_eq!(next, first, "conversation {n}, turn {turn}");
        }
    }
    assert_eq!(used.len(), UPSTREAMS.len(), "{used:?}");
    // A `prompt_cache_key` routes the call, whatever the messages, and is still not sent upstream.
    let keyed = |text: &str| {
        json!({"model": MODEL, "prompt_cache_key": "session-7",
        "messages": [{"role": "user", "content": text}]})
    };
    let first = landed(harness, CHAT, &keyed("one")).await;
    for n in 0..10 {
        let response = harness
            .post(CHAT, &keyed(&format!("other {n}")))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let seen = harness.stub.seen.lock().await.drain(..).collect::<Vec<_>>();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].body["model"], first.as_str());
        assert!(seen[0].body.get("prompt_cache_key").is_none());
    }
    let reasons = reasons(&shared);
    assert_eq!(reasons["conversation"], 24 * 4);
    assert_eq!(reasons["cache_key"], 11);
}

#[tokio::test]
async fn every_turn_of_a_messages_conversation_lands_on_one_upstream() {
    let shared = shared().await;
    let harness = &shared.harness;
    let mut used = BTreeSet::new();
    for n in 0..24 {
        let mut messages = vec![json!({"role": "user", "content": [
            {"type": "text", "text": format!("hello number {n}"), "cache_control": {"type": "ephemeral"}}]})];
        let body = |messages: &[Value]| {
            json!({"model": MODEL, "max_tokens": 64,
            "system": [{"type": "text", "text": "be brief", "cache_control": {"type": "ephemeral"}}],
            "messages": messages})
        };
        let first = landed(harness, MESSAGES, &body(&messages)).await;
        used.insert(first.clone());
        for turn in 0..3 {
            // The caller moves its cache breakpoint to the last message on each turn.
            messages[0]["content"][0]
                .as_object_mut()
                .unwrap()
                .remove("cache_control");
            messages.push(json!({"role": "assistant", "content": "the answer"}));
            messages.push(
                json!({"role": "user", "content": [{"type": "text", "text": format!("turn {turn}"),
                "cache_control": {"type": "ephemeral"}}]}),
            );
            let next = landed(harness, MESSAGES, &body(&messages)).await;
            assert_eq!(next, first, "conversation {n}, turn {turn}");
        }
    }
    assert_eq!(used.len(), UPSTREAMS.len(), "{used:?}");
    assert_eq!(
        reasons(&shared),
        BTreeMap::from([("conversation".to_owned(), 24 * 4)])
    );
}

/// Keep a response of `acc_test` as if `provider_model` had served it (`None`: an older record, from before the gateway kept it).
async fn keep(store: &MemoryResponseStore, id: &str, provider_model: Option<&str>) {
    let record = StoredResponse {
        response: json!({"id": id, "object": "response", "status": "completed",
            "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "the answer"}]}]}),
        instructions: None,
        model: MODEL.to_owned(),
        provider: "stub".to_owned(),
        provider_model: provider_model.map(str::to_owned),
        background: false,
        previous: None,
    };
    let items = vec![json!({"id": "msg_1", "type": "message", "role": "user",
        "content": [{"type": "input_text", "text": "hello"}]})];
    store.put("acc_test", id, &record, &items).await.unwrap();
}

#[tokio::test]
async fn a_create_that_continues_a_response_goes_to_the_upstream_that_served_it() {
    let shared = shared().await;
    let harness = &shared.harness;
    for upstream in UPSTREAMS {
        let id = format!("resp_{}", upstream.replace('-', "_"));
        keep(&shared.store, &id, Some(upstream)).await;
        for n in 0..8 {
            let body = json!({"model": MODEL, "store": false, "previous_response_id": id,
                "input": format!("next question {n}")});
            assert_eq!(
                landed(harness, RESPONSES, &body).await,
                upstream,
                "turn {n}"
            );
        }
    }
    // An upstream the model no longer lists, and a record that names no provider model: the conversation decides, and it
    // is the same on every turn.
    keep(&shared.store, "resp_gone", Some("json-z")).await;
    keep(&shared.store, "resp_old", None).await;
    for id in ["resp_gone", "resp_old"] {
        let body = json!({"model": MODEL, "store": false, "previous_response_id": id, "input": "and then?"});
        let first = landed(harness, RESPONSES, &body).await;
        assert!(UPSTREAMS.contains(&first.as_str()), "{first}");
        assert_eq!(landed(harness, RESPONSES, &body).await, first);
    }
    let reasons = reasons(&shared);
    assert_eq!(reasons["chain"], 3 * 8);
    assert_eq!(reasons["conversation"], 4);
}

#[tokio::test]
async fn a_stored_response_records_its_upstream_and_the_chain_follows_it() {
    let shared = shared().await;
    let harness = &shared.harness;
    let mut ids = Vec::new();
    for n in 0..6 {
        let id = format!("resp_chain{n}");
        let body =
            json!({"model": MODEL, "input": format!("start {n}"), "metadata": {"stub_id": id}});
        let upstream = landed(harness, RESPONSES, &body).await;
        ids.push((id, upstream));
    }
    for (id, upstream) in &ids {
        let mut record = None;
        for _ in 0..200 {
            record = shared.store.get("acc_test", id).await.unwrap();
            if record.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let record = record.expect("the response was stored");
        assert_eq!(record.provider, "stub");
        assert_eq!(record.provider_model.as_deref(), Some(upstream.as_str()));
        let body =
            json!({"model": MODEL, "store": false, "previous_response_id": id, "input": "more"});
        assert_eq!(&landed(harness, RESPONSES, &body).await, upstream);
    }
}

#[tokio::test]
async fn listing_models_and_counting_tokens_pick_nothing() {
    let shared = shared().await;
    let harness = &shared.harness;
    for path in [
        "/openai/v1/models",
        "/openai/v1/models/m-shared",
        "/anthropic/v1/models",
    ] {
        let response = harness
            .client
            .get(format!("{}{path}", harness.base))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{path}");
    }
    // A count needs no routing key: it goes to the model's first upstream, every time.
    for n in 0..10 {
        let body = json!({"model": MODEL, "input": format!("count me {n}")});
        let response = harness
            .post(&format!("{RESPONSES}/input_tokens"), &body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(served(harness).await, [UPSTREAMS[0]]);
    }
    assert!(picks(&shared).is_empty(), "{:?}", picks(&shared));
}

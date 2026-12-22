//! Background responses and their cancel (ADR-AG-0001, decisions 7 and 8): the create answers `queued` at once, the
//! gateway runs the call in a task, a reader sees the state and the event log, and a cancel drops the upstream stream and
//! meters what the provider counted. The memory store and the stub providers stand in for Redis and the models.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use adam_gateway::anthropic::AnthropicSettings;
use adam_gateway::background::BackgroundSettings;
use adam_gateway::catalogue::ModelEntry;
use adam_gateway::chat::ChatFlavour;
use adam_gateway::store::{
    DEFAULT_RETENTION, Marker, MemoryResponseStore, ResponseStore, StoredResponse,
};
use common::{Harness, Options, entry, start};
use serde_json::{Value, json};

const RESPONSES: &str = "/openai/v1/responses";

fn models() -> Vec<ModelEntry> {
    vec![
        entry("m-json", "json-model", &["text"]),
        entry("m-stream", "stream-model", &["text"]),
        entry("m-fail", "fail-model", &["text"]),
    ]
}

async fn gateway(options: Options) -> (Harness, Arc<MemoryResponseStore>) {
    let store = Arc::new(MemoryResponseStore::new(DEFAULT_RETENTION));
    let harness = start(Options {
        responses: Some(store.clone()),
        models: Some(models()),
        ..options
    })
    .await;
    (harness, store)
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

async fn create_background(harness: &Harness, account: &str, model: &str) -> Value {
    let response = call(harness, reqwest::Method::POST, RESPONSES, account)
        .json(&json!({"model": model, "input": "hi", "background": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

async fn read(harness: &Harness, account: &str, id: &str) -> Value {
    call(
        harness,
        reqwest::Method::GET,
        &format!("{RESPONSES}/{id}"),
        account,
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap()
}

async fn cancel(harness: &Harness, account: &str, id: &str) -> reqwest::Response {
    call(
        harness,
        reqwest::Method::POST,
        &format!("{RESPONSES}/{id}/cancel"),
        account,
    )
    .send()
    .await
    .unwrap()
}

/// Wait (up to five seconds) until the response has `status`.
async fn wait_for(harness: &Harness, account: &str, id: &str, status: &str) -> Value {
    for _ in 0..500 {
        let body = read(harness, account, id).await;
        if body["status"] == status {
            return body;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!(
        "the response {id} never became {status}: {}",
        read(harness, account, id).await
    );
}

/// The events of an SSE body: `(event name, data)`.
fn events(body: &str) -> Vec<(String, Value)> {
    body.split("\n\n")
        .filter(|block| !block.trim().is_empty())
        .map(|block| {
            let name = block
                .lines()
                .find_map(|l| l.strip_prefix("event: "))
                .unwrap()
                .to_owned();
            let data = block
                .lines()
                .find_map(|l| l.strip_prefix("data: "))
                .unwrap();
            (name, serde_json::from_str(data).unwrap())
        })
        .collect()
}

async fn replay(harness: &Harness, account: &str, id: &str, query: &str) -> Vec<(String, Value)> {
    let response = call(
        harness,
        reqwest::Method::GET,
        &format!("{RESPONSES}/{id}?stream=true{query}"),
        account,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["content-type"].to_str().unwrap(),
        "text/event-stream"
    );
    events(&response.text().await.unwrap())
}

#[tokio::test]
async fn background_needs_a_store_and_a_stored_create() {
    let harness = start(Options {
        models: Some(models()),
        ..Options::default()
    })
    .await;
    let response = call(&harness, reqwest::Method::POST, RESPONSES, "acc_a")
        .json(&json!({"model": "m-json", "input": "hi", "background": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "background_requires_store");
    assert_eq!(body["error"]["param"], "background");
    // Nothing went upstream and nothing was metered.
    assert!(harness.stub.seen.lock().await.is_empty());

    let (harness, store) = gateway(Options::default()).await;
    let response = call(&harness, reqwest::Method::POST, RESPONSES, "acc_a")
        .json(&json!({"model": "m-json", "input": "hi", "background": true, "store": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"]["code"],
        "invalid_request"
    );
    assert!(store.keys().await.is_empty());
}

#[tokio::test]
async fn a_background_create_answers_queued_at_once_and_the_task_finishes_it() {
    let (harness, store) = gateway(Options::default()).await;
    let queued = create_background(&harness, "acc_a", "m-stream").await;
    let id = queued["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("resp_"));
    assert_eq!(queued["object"], "response");
    assert_eq!(queued["status"], "queued");
    assert_eq!(queued["background"], true);
    assert_eq!(queued["model"], "m-stream");
    assert_eq!(queued["output"], json!([]));

    // The upstream has sent its first event and waits for the gate: the response is running.
    let running = wait_for(&harness, "acc_a", &id, "in_progress").await;
    assert_eq!(running["id"], id);
    // The upstream got a plain streamed create: no `background`, no `store`.
    {
        let seen = harness.stub.seen.lock().await;
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].body["stream"], true);
        assert!(seen[0].body.get("background").is_none());
        assert_eq!(seen[0].body["model"], "stream-model");
    }
    harness.stub.gate.notify_one();
    let done = wait_for(&harness, "acc_a", &id, "completed").await;
    // The gateway's id, whatever the upstream called it.
    assert_eq!(done["id"], id);
    assert_eq!(done["background"], true);
    assert_eq!(done["output"][0]["content"][0]["text"], "the answer");
    assert_eq!(done["usage"]["input_tokens"], 1000);

    // Metered exactly as a create: one usage event, `operation` `responses`, tokens of the provider. Reads add none.
    let usage = harness.usage.wait_for(1).await;
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].operation, "responses");
    assert_eq!(usage[0].prompt_tokens, 1000);
    assert_eq!(usage[0].account_id, "acc_a");
    read(&harness, "acc_a", &id).await;
    replay(&harness, "acc_a", &id, "").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(harness.usage.events().await.len(), 1);

    // Its input items are the create's, and every key carries the account.
    let items: Value = call(
        &harness,
        reqwest::Method::GET,
        &format!("{RESPONSES}/{id}/input_items"),
        "acc_a",
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(items["data"][0]["content"][0]["text"], "hi");
    let keys = store.keys().await;
    for suffix in ["", "#input", "#events", "#beat"] {
        assert!(
            keys.contains(&format!("gw:responses:acc_a:{id}{suffix}")),
            "{keys:?}"
        );
    }
    // Another account finds nothing, of any of it.
    for path in [
        format!("{RESPONSES}/{id}"),
        format!("{RESPONSES}/{id}?stream=true"),
    ] {
        let response = call(&harness, reqwest::Method::GET, &path, "acc_b")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"]["code"],
            "response_not_found"
        );
    }
}

#[tokio::test]
async fn the_event_log_is_replayed_from_a_sequence_number_and_followed_to_its_end() {
    let (harness, _) = gateway(Options::default()).await;
    let queued = create_background(&harness, "acc_a", "m-stream").await;
    let id = queued["id"].as_str().unwrap().to_owned();
    wait_for(&harness, "acc_a", &id, "in_progress").await;

    // A follower that starts while the call runs sees the end when the gate opens.
    let follower = {
        let harness_client = harness.client.clone();
        let url = format!("{}{RESPONSES}/{id}?stream=true", harness.base);
        tokio::spawn(async move {
            harness_client
                .get(url)
                .header("x-edge-verified", "1")
                .header("x-account-id", "acc_a")
                .header("x-edge-kind", "phone")
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
        })
    };
    tokio::time::sleep(Duration::from_millis(150)).await;
    harness.stub.gate.notify_one();
    let followed = events(
        &tokio::time::timeout(Duration::from_secs(5), follower)
            .await
            .unwrap()
            .unwrap(),
    );
    let names: Vec<&str> = followed.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        [
            "response.created",
            "response.output_text.delta",
            "response.completed"
        ]
    );
    // The same shapes as a streamed create, with this response's id.
    assert_eq!(followed[0].1["response"]["id"], id);
    assert_eq!(followed[2].1["response"]["id"], id);
    assert_eq!(followed[2].1["response"]["status"], "completed");

    // A replay from event 0 starts with the second event; `starting_after` past the end still ends with the terminal one.
    let after_first = replay(&harness, "acc_a", &id, "&starting_after=0").await;
    assert_eq!(after_first.len(), 2);
    assert_eq!(after_first[0].0, "response.output_text.delta");
    let after_last = replay(&harness, "acc_a", &id, "&starting_after=2").await;
    assert_eq!(after_last.len(), 1);
    assert_eq!(after_last[0].0, "response.completed");
    let junk = call(
        &harness,
        reqwest::Method::GET,
        &format!("{RESPONSES}/{id}?stream=true&starting_after=-1"),
        "acc_a",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(junk.status(), 400);
    assert_eq!(
        junk.json::<Value>().await.unwrap()["error"]["code"],
        "invalid_query_parameter"
    );
}

#[tokio::test]
async fn a_background_create_with_stream_answers_with_the_log() {
    let (harness, _) = gateway(Options::default()).await;
    harness.stub.gate.notify_one();
    let response = call(&harness, reqwest::Method::POST, RESPONSES, "acc_a")
        .json(&json!({"model": "m-stream", "input": "hi", "background": true, "stream": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let got = events(&response.text().await.unwrap());
    assert_eq!(got.last().unwrap().0, "response.completed");
    assert_eq!(got[0].0, "response.created");
}

#[tokio::test]
async fn the_log_keeps_the_first_events_and_always_the_terminal_one() {
    let (harness, _) = gateway(Options {
        background: BackgroundSettings {
            max_events: 1,
            ..BackgroundSettings::default()
        },
        ..Options::default()
    })
    .await;
    let queued = create_background(&harness, "acc_a", "m-stream").await;
    let id = queued["id"].as_str().unwrap().to_owned();
    wait_for(&harness, "acc_a", &id, "in_progress").await;
    harness.stub.gate.notify_one();
    let done = wait_for(&harness, "acc_a", &id, "completed").await;
    let log = replay(&harness, "acc_a", &id, "").await;
    let names: Vec<&str> = log.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["response.created", "response.completed"]);
    // The object has the whole answer whatever the log dropped.
    assert_eq!(done["output"][0]["content"][0]["text"], "the answer");
}

#[tokio::test]
async fn past_the_cap_the_log_drops_only_deltas_so_each_item_replays_whole() {
    // A translated upstream: the gateway renders every `added` and `done` event of the item.
    let (harness, _) = gateway(Options {
        chat: Some(ChatFlavour::default()),
        background: BackgroundSettings {
            max_events: 1,
            ..BackgroundSettings::default()
        },
        ..Options::default()
    })
    .await;
    harness.stub.gate.notify_one();
    let queued = create_background(&harness, "acc_a", "m-stream").await;
    let id = queued["id"].as_str().unwrap().to_owned();
    let done = wait_for(&harness, "acc_a", &id, "completed").await;
    let log = replay(&harness, "acc_a", &id, "").await;
    let names: Vec<&str> = log.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names.first(), Some(&"response.created"));
    assert_eq!(names.last(), Some(&"response.completed"));
    assert!(
        !names.iter().any(|name| name.ends_with(".delta")),
        "a delta past the cap was kept: {names:?}"
    );
    // The item's `done` events are kept, and carry its whole text.
    let text_done = log
        .iter()
        .find(|(name, _)| name == "response.output_text.done")
        .unwrap_or_else(|| panic!("no output_text.done in {names:?}"));
    let text = done["output"][0]["content"][0]["text"].as_str().unwrap();
    assert!(!text.is_empty());
    assert_eq!(text_done.1["text"], text);
    assert!(names.contains(&"response.output_item.done"), "{names:?}");
}

#[tokio::test]
async fn a_cancel_stops_the_call_writes_cancelled_and_meters_what_was_counted() {
    // An Anthropic upstream counts input tokens in its first event, so a cancel has something to meter.
    let (harness, _) = gateway(Options {
        anthropic: Some(AnthropicSettings::default()),
        ..Options::default()
    })
    .await;
    let queued = create_background(&harness, "acc_a", "m-stream").await;
    let id = queued["id"].as_str().unwrap().to_owned();
    wait_for(&harness, "acc_a", &id, "in_progress").await;

    let response = cancel(&harness, "acc_a", &id).await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["id"], id);
    assert_eq!(body["status"], "cancelled");
    assert_eq!(read(&harness, "acc_a", &id).await["status"], "cancelled");

    // The tokens the provider counted before the cancel are metered, once, as `responses`.
    let usage = harness.usage.wait_for(1).await;
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].operation, "responses");
    assert!(usage[0].prompt_tokens > 0);
    // The log ends with the terminal event, so a follower stops.
    let log = replay(&harness, "acc_a", &id, "").await;
    assert_eq!(log.last().unwrap().0, "response.incomplete");
    assert_eq!(log.last().unwrap().1["response"]["status"], "cancelled");

    // Cancelling a finished response answers it unchanged, and meters nothing.
    let again: Value = cancel(&harness, "acc_a", &id).await.json().await.unwrap();
    assert_eq!(again, body);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(harness.usage.events().await.len(), 1);
}

#[tokio::test]
async fn a_stop_writes_a_running_response_failed_at_once_and_meters_what_was_counted() {
    // An Anthropic upstream counts input tokens in its first event, so a stop has something to meter.
    let (harness, _) = gateway(Options {
        anthropic: Some(AnthropicSettings::default()),
        background: BackgroundSettings {
            drain_on_stop: Duration::from_millis(200),
            ..BackgroundSettings::default()
        },
        ..Options::default()
    })
    .await;
    let queued = create_background(&harness, "acc_a", "m-stream").await;
    let id = queued["id"].as_str().unwrap().to_owned();
    wait_for(&harness, "acc_a", &id, "in_progress").await;

    // The upstream never ends (the gate stays shut): after the drain, the stop stops the task.
    let started = std::time::Instant::now();
    let stopped = tokio::time::timeout(Duration::from_secs(5), harness.gateway.background.stop())
        .await
        .expect("a stop ends in its drain and its wait");
    assert_eq!(stopped, 1);
    assert!(
        started.elapsed() >= Duration::from_millis(200),
        "the drain was not given"
    );
    assert_eq!(harness.gateway.background.running(), 0);

    // Written `failed` by the stop, not 30 s later by a reader that finds the heartbeat stale.
    let body = read(&harness, "acc_a", &id).await;
    assert_eq!(body["status"], "failed");
    assert_eq!(body["error"]["code"], "server_error");
    let log = replay(&harness, "acc_a", &id, "").await;
    assert_eq!(log.last().unwrap().1["response"]["status"], "failed");

    // What the provider counted is metered, once, before `main` flushes the debits.
    let usage = harness.usage.wait_for(1).await;
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].operation, "responses");
    assert!(usage[0].prompt_tokens > 0);
}

#[tokio::test]
async fn a_stop_lets_a_response_that_ends_in_the_drain_complete() {
    let (harness, _) = gateway(Options::default()).await;
    let queued = create_background(&harness, "acc_a", "m-stream").await;
    let id = queued["id"].as_str().unwrap().to_owned();
    wait_for(&harness, "acc_a", &id, "in_progress").await;
    let stop = tokio::spawn({
        let gateway = std::sync::Arc::clone(&harness.gateway);
        async move { gateway.background.stop().await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    harness.stub.gate.notify_one();
    assert_eq!(stop.await.unwrap(), 0, "nothing was left to stop");
    assert_eq!(read(&harness, "acc_a", &id).await["status"], "completed");
    // With nothing running, a stop returns at once.
    let started = std::time::Instant::now();
    assert_eq!(harness.gateway.background.stop().await, 0);
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn cancelling_a_completed_response_answers_it_unchanged() {
    let (harness, _) = gateway(Options::default()).await;
    let queued = create_background(&harness, "acc_a", "m-stream").await;
    let id = queued["id"].as_str().unwrap().to_owned();
    wait_for(&harness, "acc_a", &id, "in_progress").await;
    harness.stub.gate.notify_one();
    let done = wait_for(&harness, "acc_a", &id, "completed").await;
    let answer: Value = cancel(&harness, "acc_a", &id).await.json().await.unwrap();
    assert_eq!(answer, done);
}

#[tokio::test]
async fn cancel_refuses_what_is_not_a_background_response_and_what_is_not_the_callers() {
    let (harness, _) = gateway(Options::default()).await;
    // A plain create, stored.
    let plain: Value = call(&harness, reqwest::Method::POST, RESPONSES, "acc_a")
        .json(&json!({"model": "m-json", "input": "hi", "metadata": {"stub_id": "resp_plain"}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(plain["id"], "resp_plain");
    harness.usage.wait_for(1).await;
    for _ in 0..200 {
        if read(&harness, "acc_a", "resp_plain").await["id"] == "resp_plain" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let response = cancel(&harness, "acc_a", "resp_plain").await;
    assert_eq!(response.status(), 400);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"]["code"],
        "not_background"
    );

    let queued = create_background(&harness, "acc_a", "m-stream").await;
    let id = queued["id"].as_str().unwrap().to_owned();
    wait_for(&harness, "acc_a", &id, "in_progress").await;
    let other = cancel(&harness, "acc_b", &id).await;
    assert_eq!(other.status(), 404);
    assert_eq!(
        other.json::<Value>().await.unwrap()["error"]["code"],
        "response_not_found"
    );
    // The other account's cancel changed nothing.
    assert_eq!(read(&harness, "acc_a", &id).await["status"], "in_progress");
    let unknown = cancel(&harness, "acc_a", "resp_nothing").await;
    assert_eq!(unknown.status(), 404);
    let no_caller = harness
        .client
        .post(format!("{}{RESPONSES}/{id}/cancel", harness.base))
        .send()
        .await
        .unwrap();
    assert_eq!(no_caller.status(), 401);
    harness.stub.gate.notify_one();
}

#[tokio::test]
async fn without_a_store_cancel_is_a_501() {
    let harness = start(Options {
        models: Some(models()),
        ..Options::default()
    })
    .await;
    let response = cancel(&harness, "acc_a", "resp_x").await;
    assert_eq!(response.status(), 501);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"]["code"],
        "response_store_disabled"
    );
}

#[tokio::test]
async fn a_replica_at_capacity_refuses_with_429_until_a_task_ends() {
    let (harness, _) = gateway(Options {
        background: BackgroundSettings {
            max_running: 1,
            ..BackgroundSettings::default()
        },
        ..Options::default()
    })
    .await;
    let first = create_background(&harness, "acc_a", "m-stream").await;
    let id = first["id"].as_str().unwrap().to_owned();
    wait_for(&harness, "acc_a", &id, "in_progress").await;
    let refused = call(&harness, reqwest::Method::POST, RESPONSES, "acc_a")
        .json(&json!({"model": "m-stream", "input": "hi", "background": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 429);
    let body: Value = refused.json().await.unwrap();
    assert_eq!(body["error"]["code"], "background_capacity");
    assert_eq!(body["error"]["type"], "rate_limit_error");
    // The refused create went nowhere.
    assert_eq!(harness.stub.seen.lock().await.len(), 1);

    // A normal create is not a background task: it is not counted.
    harness.stub.gate.notify_one();
    wait_for(&harness, "acc_a", &id, "completed").await;
    // The place is free again (the task drops its permit as it ends).
    let mut accepted = false;
    for _ in 0..100 {
        let response = call(&harness, reqwest::Method::POST, RESPONSES, "acc_a")
            .json(&json!({"model": "m-json", "input": "hi", "background": true}))
            .send()
            .await
            .unwrap();
        if response.status() == 200 {
            accepted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(accepted);
}

#[tokio::test]
async fn a_task_that_stopped_beating_reads_as_failed_and_is_written_so() {
    let (harness, store) = gateway(Options::default()).await;
    let object = json!({"id": "resp_stale", "object": "response", "status": "in_progress", "background": true,
        "output": [], "model": "m-json", "created_at": 1_790_000_000});
    let record = StoredResponse {
        response: object,
        instructions: None,
        model: "m-json".to_owned(),
        provider: "stub".to_owned(),
        provider_model: None,
        background: true,
        previous: None,
    };
    store
        .put("acc_a", "resp_stale", &record, &[json!({"id": "msg_1"})])
        .await
        .unwrap();
    // A beat from a minute ago: older than the default 30 seconds.
    let old = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        - 60_000;
    store
        .set_marker("acc_a", "resp_stale", Marker::Heartbeat, old)
        .await
        .unwrap();
    let body = read(&harness, "acc_a", "resp_stale").await;
    assert_eq!(body["status"], "failed");
    assert_eq!(body["error"]["code"], "server_error");
    // Written, not only reported.
    let kept = store.get("acc_a", "resp_stale").await.unwrap().unwrap();
    assert_eq!(kept.response["status"], "failed");
    // A follower of it sees the end.
    let log = replay(&harness, "acc_a", "resp_stale", "").await;
    assert_eq!(log.last().unwrap().0, "response.failed");

    // A response with a fresh beat is left alone, and one that never beat is stale.
    let fresh = StoredResponse {
        response: json!({"id": "resp_fresh", "object": "response", "status": "in_progress", "background": true, "output": []}),
        ..record.clone()
    };
    store.put("acc_a", "resp_fresh", &fresh, &[]).await.unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    store
        .set_marker("acc_a", "resp_fresh", Marker::Heartbeat, now)
        .await
        .unwrap();
    assert_eq!(
        read(&harness, "acc_a", "resp_fresh").await["status"],
        "in_progress"
    );
    let never = StoredResponse {
        response: json!({"id": "resp_never", "object": "response", "status": "queued", "background": true, "output": []}),
        ..record
    };
    store.put("acc_a", "resp_never", &never, &[]).await.unwrap();
    assert_eq!(
        read(&harness, "acc_a", "resp_never").await["status"],
        "failed"
    );
}

#[tokio::test]
async fn an_upstream_refusal_fails_the_response_with_its_message() {
    let (harness, _) = gateway(Options::default()).await;
    let queued = create_background(&harness, "acc_a", "m-fail").await;
    let id = queued["id"].as_str().unwrap().to_owned();
    let failed = wait_for(&harness, "acc_a", &id, "failed").await;
    assert_eq!(failed["error"]["message"], "slow down");
    assert_eq!(failed["error"]["code"], "server_error");
    // A refused call is not metered.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(harness.usage.events().await.is_empty());
}

#[tokio::test]
async fn a_translated_upstream_runs_a_background_response_too() {
    let (harness, _) = gateway(Options {
        chat: Some(ChatFlavour::default()),
        ..Options::default()
    })
    .await;
    let queued = create_background(&harness, "acc_a", "m-stream").await;
    let id = queued["id"].as_str().unwrap().to_owned();
    wait_for(&harness, "acc_a", &id, "in_progress").await;
    harness.stub.gate.notify_one();
    let done = wait_for(&harness, "acc_a", &id, "completed").await;
    assert_eq!(done["id"], id);
    assert_eq!(done["output"][0]["content"][0]["text"], "the answer");
    let usage = harness.usage.wait_for(1).await;
    assert_eq!(usage[0].operation, "responses");
    // The chat upstream was asked as a plain streamed call.
    let seen = harness.stub.seen.lock().await;
    assert_eq!(seen[0].path, "/chat/completions");
    assert!(seen[0].body.get("background").is_none());
    drop(seen);
    let log = replay(&harness, "acc_a", &id, "").await;
    assert_eq!(log.last().unwrap().0, "response.completed");
}

#[tokio::test]
async fn a_later_create_continues_from_a_background_response_by_replaying_its_history() {
    let (harness, _) = gateway(Options::default()).await;
    let queued = create_background(&harness, "acc_a", "m-stream").await;
    let id = queued["id"].as_str().unwrap().to_owned();
    wait_for(&harness, "acc_a", &id, "in_progress").await;
    harness.stub.gate.notify_one();
    wait_for(&harness, "acc_a", &id, "completed").await;
    let next = call(&harness, reqwest::Method::POST, RESPONSES, "acc_a")
        .json(&json!({"model": "m-json", "input": "and then", "previous_response_id": id}))
        .send()
        .await
        .unwrap();
    assert_eq!(next.status(), 200);
    let seen = harness.stub.seen.lock().await;
    let sent = &seen.last().unwrap().body;
    // The id is the gateway's own: the upstream never saw it, so the history went in `input` instead.
    assert!(sent.get("previous_response_id").is_none());
    assert!(sent["input"].as_array().unwrap().len() >= 3);
}

async fn create_raw(harness: &Harness, body: &str) -> reqwest::Response {
    call(harness, reqwest::Method::POST, RESPONSES, "acc_a")
        .header("content-type", "application/json")
        .body(body.to_owned())
        .send()
        .await
        .unwrap()
}

/// The create is judged on the request the gateway parsed and sends on, not on a second reading of the bytes: a member
/// written twice means what the parser takes (the last), so the check and the upstream see the same value.
#[tokio::test]
async fn a_member_written_twice_is_judged_as_it_is_parsed_without_a_store() {
    let harness = start(Options {
        models: Some(models()),
        ..Options::default()
    })
    .await;
    for body in [
        r#"{"model":"m-json","input":"hi","background":false,"background":true}"#,
        r#"{"background":false,"model":"m-json","input":"hi","background":true}"#,
    ] {
        let response = create_raw(&harness, body).await;
        assert_eq!(response.status(), 400, "{body}");
        let answer: Value = response.json().await.unwrap();
        assert_eq!(answer["error"]["code"], "background_requires_store");
    }
    assert!(harness.stub.seen.lock().await.is_empty());
}

#[tokio::test]
async fn a_member_written_twice_runs_as_a_background_create_or_not_at_all() {
    let (harness, _) = gateway(Options::default()).await;
    let response = create_raw(
        &harness,
        r#"{"model":"m-json","input":"hi","background":false,"background":true}"#,
    )
    .await;
    assert_eq!(response.status(), 200);
    let queued: Value = response.json().await.unwrap();
    assert_eq!(queued["status"], "queued");
    assert_eq!(queued["background"], true);
    let id = queued["id"].as_str().unwrap().to_owned();
    wait_for(&harness, "acc_a", &id, "completed").await;
    // The task called the provider as a plain streamed create.
    let seen = harness.stub.seen.lock().await;
    assert_eq!(seen.len(), 1);
    assert!(seen[0].body.get("background").is_none());
    drop(seen);

    // The other order is a plain create, and it goes up as one.
    let (harness, _) = gateway(Options::default()).await;
    let response = create_raw(
        &harness,
        r#"{"model":"m-json","input":"hi","background":true,"background":false}"#,
    )
    .await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["status"],
        "completed"
    );
    let seen = harness.stub.seen.lock().await;
    assert_eq!(seen[0].body["background"], false);
}

#[tokio::test]
async fn background_that_is_not_a_boolean_is_refused_before_any_call() {
    let (harness, _) = gateway(Options::default()).await;
    for value in ["\"true\"", "1", "\"yes\"", "{}", "[true]"] {
        let body = format!(r#"{{"model":"m-json","input":"hi","background":{value}}}"#);
        let response = create_raw(&harness, &body).await;
        assert_eq!(response.status(), 400, "{body}");
        let answer: Value = response.json().await.unwrap();
        assert_eq!(answer["error"]["code"], "invalid_request", "{body}");
    }
    // `null` and `false` still mean a plain create.
    for value in ["null", "false"] {
        let body = format!(r#"{{"model":"m-json","input":"hi","background":{value}}}"#);
        assert_eq!(create_raw(&harness, &body).await.status(), 200, "{body}");
    }
    assert_eq!(harness.stub.seen.lock().await.len(), 2);
}

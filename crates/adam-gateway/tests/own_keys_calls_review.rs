//! The call path of a person's own model, second round (the review of the first): what is counted when a call ends in any way, what
//! is booked before the provider is asked, what the provider's error words can reach, and what a metric may say.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;
#[path = "support/own_calls.rs"]
mod own_calls_support;

use std::sync::atomic::Ordering;
use std::time::Duration;

use adam_gateway::own_keys::OwnProvider;
use adam_gateway::own_keys::directory::{KeyState, OwnKeyDirectory};
use common::Options;
use futures_util::StreamExt as _;
use own_calls_support::*;
use serde_json::{Value, json};

const RESPONSES: &str = "/openai/v1/responses";

/// The estimate of a request whose only text is `input`: the model's name is not text sent to it.
fn est(_model: &str, input: &str) -> u64 {
    input.len().div_ceil(4) as u64
}

fn ok_name() -> String {
    name(OwnProvider::Openai, "ok")
}

async fn with_store() -> Rig {
    rig_with(
        Duration::from_secs(60),
        Options {
            responses: Some(std::sync::Arc::new(
                adam_gateway::store::MemoryResponseStore::new(
                    adam_gateway::store::DEFAULT_RETENTION,
                ),
            )),
            ..Options::default()
        },
        true,
    )
    .await
}

/// SECURITY (1). A call that ends before the answer is returned still counts at least its estimate: the client that leaves, a
/// provider that does not answer in time, an unstreamed answer that is cut.
#[tokio::test]
async fn an_unstreamed_call_that_ends_early_still_counts_its_estimate() {
    // The client leaves while the provider thinks.
    let r = rig().await;
    let model = name(OwnProvider::Openai, "gatejson");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(300))
        .build()
        .unwrap();
    let gone = client
        .post(format!("{}{RESPONSES}", r.harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", ALICE)
        .header("x-edge-sub", ALICE)
        .json(&json!({"model": model, "input": "hello there"}))
        .send()
        .await;
    assert!(gone.is_err(), "the client gave up");
    r.fake.open();
    let want = est(&model, "hello there");
    assert_eq!(
        r.wait_day_tokens(OwnProvider::Openai, want).await,
        want,
        "the client left"
    );

    // The provider does not answer in time (the call's own deadline).
    let slow = rig_with(Duration::from_millis(300), Options::default(), true).await;
    let model = name(OwnProvider::Openai, "slow");
    let reply = slow.responses(&model, false).await;
    assert_eq!(reply.status, 502);
    let want = est(&model, "hello there");
    assert_eq!(
        slow.wait_day_tokens(OwnProvider::Openai, want).await,
        want,
        "the provider timed out"
    );

    // An unstreamed answer cut in the middle.
    let cut = rig().await;
    let model = name(OwnProvider::Openai, "cutjson");
    assert_eq!(cut.responses(&model, false).await.status, 502);
    let want = est(&model, "hello there");
    assert_eq!(
        cut.wait_day_tokens(OwnProvider::Openai, want).await,
        want,
        "the answer was cut"
    );
}

/// SECURITY (2). The estimate is booked before the provider is asked, so a call that is in flight is already on the counter.
#[tokio::test]
async fn the_estimate_is_booked_before_the_provider_is_asked() {
    let r = rig().await;
    let model = name(OwnProvider::Openai, "gate");
    let calling = async { r.responses(&model, true).await };
    let looking = async {
        for _ in 0..500 {
            if r.fake.hits() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let booked = r.day_tokens(OwnProvider::Openai).await;
        r.fake.open();
        booked
    };
    let (reply, booked) = tokio::join!(calling, looking);
    assert_eq!(reply.status, 200);
    assert_eq!(booked, est(&model, "hello there"), "booked while in flight");
    // And settled to what the provider counted, not twice.
    assert_eq!(r.wait_day_tokens(OwnProvider::Openai, 150).await, 150);
}

/// SECURITY (2). A counter that can be read and cannot be written is a store that does not answer: 503, and no provider is asked.
#[tokio::test]
async fn a_counter_that_can_be_read_but_not_written_refuses_the_call() {
    let r = rig().await;
    r.meter.write_down.store(true, Ordering::SeqCst);
    let reply = r.responses(&ok_name(), false).await;
    assert_eq!(
        (reply.status, reply.json()["error"]["code"].clone()),
        (503, json!("own_key_unavailable")),
        "{}",
        reply.text
    );
    assert_eq!(r.fake.hits(), 0);
    r.meter.write_down.store(false, Ordering::SeqCst);
    assert_eq!(r.responses(&ok_name(), false).await.status, 200);
}

/// SECURITY (3, 7). What a call counts: the larger of the total and input plus output; the estimate when the usage is zero, negative
/// or too large to be a count. `served` holds only what the provider counted.
#[tokio::test]
async fn a_usage_that_is_zero_negative_or_huge_is_not_a_small_count() {
    let model = ok_name();
    let estimate = est(&model, "hello there") + 3;
    for (usage, day, served) in [
        (
            json!({"input_tokens": 5000, "output_tokens": 500, "total_tokens": 0}),
            5500,
            Some(5500),
        ),
        (
            json!({"input_tokens": 0, "output_tokens": 0, "total_tokens": 0}),
            estimate,
            None,
        ),
        (
            json!({"input_tokens": -5, "output_tokens": 7, "total_tokens": 2}),
            estimate,
            None,
        ),
        (
            json!({"input_tokens": 18_446_744_073_709_551_615_u64, "output_tokens": 7}),
            estimate,
            None,
        ),
        (
            json!({"input_tokens": 1e30, "output_tokens": 7}),
            estimate,
            None,
        ),
    ] {
        let r = rig().await;
        *r.fake.usage_raw.lock().await = Some(usage.clone());
        assert_eq!(r.responses(&model, false).await.status, 200);
        assert_eq!(
            r.wait_day_tokens(OwnProvider::Openai, day).await,
            day,
            "{usage}"
        );
        let served_now = r
            .dir
            .served(ALICE, "2026-12")
            .await
            .unwrap()
            .get(&model)
            .copied();
        assert_eq!(
            served_now, served,
            "{usage}: served holds only what the provider counted"
        );
    }
}

/// SECURITY (4). The estimate is of what is sent: the history that `previous_response_id` brings back, and a text that happens to
/// start with `data:`.
#[tokio::test]
async fn the_estimate_counts_the_history_and_a_text_that_starts_with_data() {
    let r = with_store().await;
    let model = name(OwnProvider::Openai, "nocount");
    let first = "x".repeat(400);
    let reply = r
        .call_at(
            RESPONSES,
            ALICE,
            ALICE,
            &json!({"model": model, "input": first}),
        )
        .await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    let id = reply.json()["id"].as_str().unwrap().to_owned();
    let after_first = r.wait_day_tokens(OwnProvider::Openai, 1).await;
    let reply = r
        .call_at(
            RESPONSES,
            ALICE,
            ALICE,
            &json!({"model": model, "input": "second", "previous_response_id": id}),
        )
        .await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    let delta = r
        .wait_day_tokens(OwnProvider::Openai, after_first + 100)
        .await
        - after_first;
    assert!(
        delta >= 100,
        "the 400 bytes of history were not counted: {delta}"
    );

    let r = rig().await;
    let text = format!("data: {}", "a".repeat(400));
    assert_eq!(
        r.call_at(
            RESPONSES,
            ALICE,
            ALICE,
            &json!({"model": name(OwnProvider::Openai, "nocount"), "input": text})
        )
        .await
        .status,
        200
    );
    assert!(
        r.wait_day_tokens(OwnProvider::Openai, 100).await >= 100,
        "a text that starts with data: counted 0"
    );
}

/// SECURITY (5). No answer, streamed or not, holds the provider's own error words, on any of the three wires; and what the response
/// store keeps is clean too.
#[tokio::test]
async fn an_error_the_provider_sends_in_a_success_is_never_passed_on() {
    let r = with_store().await;
    for (provider, id, stream) in [
        (OwnProvider::Openai, "ejson200", false),
        (OwnProvider::Openai, "efailed", true),
        (OwnProvider::Openai, "eerror", true),
        (OwnProvider::Anthropic, "err", true),
        (OwnProvider::Openrouter, "err", true),
    ] {
        r.vault.put(VID, provider, 1, KEY).await;
        r.dir
            .put(ALICE, provider, &entry(provider, &[id], 1, None))
            .await
            .unwrap();
        let reply = r.responses(&name(provider, id), stream).await;
        let shown = format!("{id} {} {:?} {}", reply.status, reply.headers, reply.text);
        assert!(!shown.contains("PLANTED"), "{shown}");
        assert!(!shown.contains("Incorrect API key"), "{shown}");
        assert!(!shown.contains("invalid_api_key"), "{shown}");
    }
    // The store holds nothing of it either.
    let found = r
        .harness
        .client
        .get(format!("{}{RESPONSES}/resp_1", r.harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", ALICE)
        .header("x-edge-sub", ALICE)
        .send()
        .await
        .unwrap();
    let text = found.text().await.unwrap();
    assert!(
        !text.contains("PLANTED") && !text.contains("Incorrect"),
        "{text}"
    );
}

/// SECURITY (6). A metric says `own`: never the name of the model, the provider's id or the model the provider named.
#[tokio::test]
async fn a_metric_holds_no_own_name_no_provider_and_no_response_model() {
    let r = rig().await;
    for id in ["ok", "nocount", "e500", "e401"] {
        r.dir
            .set_state(ALICE, OwnProvider::Openai, 1, KeyState::Ready)
            .await
            .unwrap();
        for stream in [false, true] {
            let _ = r.responses(&name(OwnProvider::Openai, id), stream).await;
        }
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    r.harness.pipelines.flush();
    let mut shown = Vec::new();
    for resource in r.metrics.get_finished_metrics().unwrap() {
        for scope in resource.scope_metrics() {
            for metric in scope.metrics() {
                shown.push(format!("{} {:?}", metric.name(), metric.data()));
            }
        }
    }
    let all = shown.join("\n");
    assert!(all.contains("llm_"), "the metrics were collected");
    for banned in [
        "own.openai",
        "gpt-4.1",
        "\"openai\"",
        "own:openai",
        "nocount",
        "e500",
    ] {
        assert!(!all.contains(banned), "a metric says `{banned}`");
    }
}

/// SECURITY. An own call by a person with no balance is served under `enforce`; a platform model is not.
#[tokio::test]
async fn a_person_with_no_balance_can_call_their_own_model_under_enforce() {
    use adam_gateway::budget::{BudgetDecision, BudgetMode};
    let options = Options {
        budget: Some((
            BudgetMode::Enforce,
            std::sync::Arc::new(adam_gateway::testkit::FixedBudget(Ok(
                BudgetDecision::Exhausted,
            ))),
        )),
        ..Options::default()
    };
    let r = rig_with(Duration::from_secs(60), options, true).await;
    assert_eq!(r.responses(&ok_name(), false).await.status, 200);
    let platform = r
        .call_at(
            RESPONSES,
            ALICE,
            ALICE,
            &json!({"model": "m-json", "input": "hi"}),
        )
        .await;
    assert_eq!(platform.status, 402, "a platform model is still charged");
    assert_eq!(r.debited().await, 0);
}

/// SECURITY. The rate limit of an own name is the person's own: names made up by others never use up a limit that all people share.
#[tokio::test]
async fn made_up_names_cannot_use_up_a_limit_everybody_shares() {
    use adam_request_verify::testkit::{FixedClock, MemoryStore};
    let options = Options {
        limits: Some(common::LimitsSetup {
            window_secs: 60,
            default: Some(adam_gateway::config::ModelLimitSection {
                per_account: None,
                total: Some(1),
            }),
            models: std::collections::BTreeMap::new(),
            store: MemoryStore::new(),
            clock: FixedClock::at(1_900_000_050),
        }),
        ..Options::default()
    };
    let r = rig_with(Duration::from_secs(60), options, true).await;
    for i in 0..5 {
        let made_up = format!("own.openai.made-up-{i}");
        assert_eq!(
            r.call_at(
                RESPONSES,
                "bob",
                "bob",
                &json!({"model": made_up, "input": "x"})
            )
            .await
            .status,
            404
        );
    }
    assert_eq!(r.responses(&ok_name(), false).await.status, 200);
}

/// SECURITY. The directory is read once for a call, so a store that fails in between cannot turn into a 404.
#[tokio::test]
async fn a_call_reads_the_directory_once() {
    let r = rig().await;
    let before = r.dir.reads();
    assert_eq!(r.responses(&ok_name(), false).await.status, 200);
    let used = r.dir.reads() - before;
    // One read of the person's keys is seven entries; the second, third read of the first round are gone.
    assert!(
        used <= 7,
        "the directory was read {used} entries for one call"
    );
}

/// SECURITY. The count is made when the answer ends, not when the connection is dropped: the stream is still open.
#[tokio::test]
async fn a_streamed_call_is_counted_at_its_last_event_not_when_it_is_dropped() {
    let r = rig().await;
    let model = name(OwnProvider::Openai, "gate2");
    let response = r
        .harness
        .client
        .post(format!("{}{RESPONSES}", r.harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", ALICE)
        .header("x-edge-sub", ALICE)
        .json(&json!({"model": model, "input": "hello there", "stream": true}))
        .send()
        .await
        .unwrap();
    let mut body = response.bytes_stream();
    let mut seen = String::new();
    while let Some(chunk) = body.next().await {
        seen.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
        if seen.contains("response.completed") {
            break;
        }
    }
    // The terminal event came; the provider has not closed. The call is counted already.
    assert_eq!(r.wait_day_tokens(OwnProvider::Openai, 150).await, 150);
    r.fake.open();
}

/// SECURITY. A stream that is cut counts its input and the text streamed so far.
#[tokio::test]
async fn a_cut_stream_counts_its_input_and_the_text_it_streamed() {
    let r = rig().await;
    let model = name(OwnProvider::Openai, "cut");
    let _ = r.responses(&model, true).await;
    // "the answer" is 10 bytes: 3 tokens.
    let want = est(&model, "hello there") + 3;
    assert_eq!(r.wait_day_tokens(OwnProvider::Openai, want).await, want);
    assert!(
        r.dir.served(ALICE, "2026-12").await.unwrap().is_empty(),
        "served holds only what the provider counted"
    );
}

/// SECURITY. A provider 4xx that is not 401 or 429 is the caller's request: a fixed 400 with the provider's status, never its words.
/// A 403 included, and none of them marks the key refused.
#[tokio::test]
async fn a_request_the_provider_rejects_is_a_400_with_our_words() {
    let r = rig().await;
    for status in [400, 403, 404, 422] {
        let reply = r
            .responses(&name(OwnProvider::Openai, &format!("e{status}")), false)
            .await;
        assert_eq!(reply.status, 400, "{status}: {}", reply.text);
        let body = reply.json();
        assert_eq!(body["error"]["code"], "provider_rejected_request");
        assert_eq!(
            body["error"]["message"],
            format!("The provider rejected the request (HTTP {status}).")
        );
        assert!(!reply.text.contains("PLANTED") && !reply.text.contains("Incorrect"));
        assert_eq!(
            r.dir
                .get(ALICE, OwnProvider::Openai)
                .await
                .unwrap()
                .unwrap()
                .state,
            KeyState::Ready,
            "{status} did not refuse the key"
        );
    }
    assert_eq!(r.debited().await, 0);
}

/// The Responses WebSocket mode: served on the signed path, refused on the edge's identity headers even with a person id.
#[tokio::test]
async fn the_websocket_door_serves_the_signed_person_and_refuses_the_edges_headers() {
    use futures_util::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
    for (signed, served) in [(true, true), (false, false)] {
        let r = rig_with(Duration::from_secs(60), Options::default(), signed).await;
        let url = format!(
            "{}/openai/v1/responses",
            r.harness.base.replacen("http", "ws", 1)
        );
        let mut request = url.into_client_request().unwrap();
        let headers = request.headers_mut();
        headers.insert("x-edge-verified", "1".parse().unwrap());
        headers.insert("x-account-id", ALICE.parse().unwrap());
        headers.insert("x-edge-sub", ALICE.parse().unwrap());
        let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        socket
            .send(Message::text(
                json!({"type": "response.create", "model": ok_name(), "input": "hello there"})
                    .to_string(),
            ))
            .await
            .unwrap();
        let mut kinds = Vec::new();
        let mut errors = Vec::new();
        while let Ok(Some(Ok(frame))) =
            tokio::time::timeout(Duration::from_secs(5), socket.next()).await
        {
            if let Message::Text(text) = frame {
                let event: Value = serde_json::from_str(text.as_str()).unwrap();
                kinds.push(event["type"].as_str().unwrap().to_owned());
                if event["type"] == "error" {
                    errors.push(event["error"]["code"].clone());
                }
                if matches!(event["type"].as_str(), Some("response.completed" | "error")) {
                    break;
                }
            }
        }
        if served {
            assert!(
                kinds.contains(&"response.completed".to_owned()),
                "{kinds:?}"
            );
            assert_eq!(r.wait_day_tokens(OwnProvider::Openai, 150).await, 150);
        } else {
            assert_eq!(errors, [json!("model_not_found")], "{kinds:?}");
            assert_eq!(r.fake.hits(), 0);
            assert_eq!(r.vault.reads(), 0);
        }
    }
}

/// The speech and the transcription doors refuse an own model, clearly.
#[tokio::test]
async fn the_speech_and_transcription_doors_refuse_an_own_model() {
    let r = rig().await;
    let speech = r
        .call_at(
            "/openai/v1/audio/speech",
            ALICE,
            ALICE,
            &json!({"model": ok_name(), "input": "hi", "voice": "x"}),
        )
        .await;
    assert_eq!(
        (speech.status, speech.json()["error"]["code"].clone()),
        (400, json!("own_model_unsupported")),
        "{}",
        speech.text
    );
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36_u32 + 16_000).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&8000_u32.to_le_bytes());
    wav.extend_from_slice(&16_000_u32.to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&16_000_u32.to_le_bytes());
    wav.resize(wav.len() + 16_000, 0);
    let mut writer = adam_gateway::multipart::FormWriter::new();
    writer.file("file", "a.wav", "audio/wav", &wav);
    writer.text("model", &ok_name());
    let (content_type, body) = writer.finish();
    let reply = r
        .harness
        .client
        .post(format!("{}/openai/v1/audio/transcriptions", r.harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", ALICE)
        .header("x-edge-sub", ALICE)
        .header("content-type", content_type)
        .body(body.to_vec())
        .send()
        .await
        .unwrap();
    let status = reply.status().as_u16();
    let text = reply.text().await.unwrap();
    assert_eq!(status, 400, "{text}");
    assert!(text.contains("own_model_unsupported"), "{text}");
    assert_eq!(r.fake.hits(), 0);
}

/// SECURITY. A usage that is zero, negative, too large or missing is no count, on every wire an own key speaks: the call is counted
/// by its estimate (the booking stands), `served` holds nothing, and no usage event is written. The adapter of a translated wire
/// cleans such a count into a small number for a platform model; for an own key it says so.
#[tokio::test]
async fn a_bad_usage_on_a_translated_wire_is_no_count_and_no_event() {
    let huge = 18_446_744_073_709_551_615_u64;
    // A completed answer without a usable count counts its booking and its text ("the answer": 10 bytes, 3 tokens).
    let estimate = est("", "hello there") + 3;
    // (provider, the provider's own usage object, or none for a usage that is missing)
    let cases = [
        (
            OwnProvider::Openai,
            Some(json!({"input_tokens": -5, "output_tokens": 7, "total_tokens": 2})),
        ),
        (
            OwnProvider::Openai,
            Some(json!({"input_tokens": huge, "output_tokens": 7})),
        ),
        (
            OwnProvider::Openai,
            Some(json!({"input_tokens": 0, "output_tokens": 0, "total_tokens": 0})),
        ),
        (OwnProvider::Openai, None),
        (
            OwnProvider::Anthropic,
            Some(json!({"input_tokens": -5, "output_tokens": 7})),
        ),
        (
            OwnProvider::Anthropic,
            Some(json!({"input_tokens": huge, "output_tokens": 7})),
        ),
        (
            OwnProvider::Anthropic,
            Some(json!({"input_tokens": 0, "output_tokens": 0})),
        ),
        (OwnProvider::Anthropic, None),
        (
            OwnProvider::Openrouter,
            Some(json!({"prompt_tokens": -5, "completion_tokens": 7, "total_tokens": 2})),
        ),
        (
            OwnProvider::Mistral,
            Some(json!({"prompt_tokens": huge, "completion_tokens": 7})),
        ),
        (
            OwnProvider::Fireworks,
            Some(json!({"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0})),
        ),
        (OwnProvider::Together, None),
    ];
    for (provider, usage) in cases {
        for stream in [false, true] {
            let r = rig().await;
            r.vault.put(VID, provider, 1, KEY).await;
            let id = if usage.is_some() { "ok" } else { "nocount" };
            r.dir
                .put(ALICE, provider, &entry(provider, &[id], 1, None))
                .await
                .unwrap();
            let shown = format!("{} {usage:?} stream={stream}", provider.id());
            *r.fake.usage_raw.lock().await = usage.clone();
            let reply = r.responses(&name(provider, id), stream).await;
            assert_eq!(reply.status, 200, "{shown}: {}", reply.text);
            let counted = r.wait_day_tokens(provider, estimate).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(
                r.day_tokens(provider).await,
                estimate,
                "{shown} (first read {counted})"
            );
            assert!(
                r.dir.served(ALICE, "2026-12").await.unwrap().is_empty(),
                "{shown}"
            );
            assert!(
                r.log.events().await.is_empty(),
                "{shown}: no count, no event"
            );
            assert!(
                !reply.text.contains("unreadable"),
                "{shown}: the marker is the gateway's: {}",
                reply.text
            );
            assert_eq!(r.debited().await, 0);
        }
    }
}

/// The platform is charged the numbers it always was charged: the new member of the usage changes nothing for a platform model.
#[tokio::test]
async fn a_platform_models_usage_is_read_as_before() {
    use adam_gateway::tokens::Usage;
    let usage =
        Usage::from_chat(&json!({"prompt_tokens": -5, "completion_tokens": 7, "total_tokens": 2}))
            .unwrap();
    assert_eq!(
        (usage.input_tokens, usage.output_tokens, usage.total_tokens),
        (0, 7, 2)
    );
    assert!(usage.unreadable);
    let fine = Usage::from_chat(&json!({"prompt_tokens": 5, "completion_tokens": 7})).unwrap();
    assert_eq!(
        (
            fine.input_tokens,
            fine.output_tokens,
            fine.total_tokens,
            fine.unreadable
        ),
        (5, 7, 12, false)
    );
}

//! Speech to text: `POST /openai/v1/audio/transcriptions` in front of a fake upstream, once for each adapter (OpenAI's file API and
//! whisper.cpp's native server). The door's budget gate, its limits, its debit (`audio.seconds`), its `billing_id`, its refusals,
//! and an upstream's error passed back the way the text doors pass it.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use adam_billing::{FakeBilling, MeteredUsage};
use adam_gateway::budget::{BudgetDecision, BudgetMode, BudgetSource, BudgetUnavailable};
use adam_gateway::catalogue::{ModelEntry, ModelKind};
use adam_gateway::debit::{DebitQueue, DebitSettings, DebitingSink};
use adam_gateway::multipart::{FormWriter, parse};
use adam_gateway::provider_openai_audio::OpenAiAudio;
use adam_gateway::provider_whispercpp::WhisperCpp;
use adam_gateway::telemetry::Pipelines;
use adam_gateway::testkit::{FixedBudget, MemoryUsageSink};
use adam_gateway::transcribe::{Audio, TranscribeError, TranscribeRequest, Transcriber, Upstream};
use adam_gateway::transcriptions::SpeechSettings;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use common::{Harness, Options, entry, start};
use opentelemetry_sdk::logs::InMemoryLogExporter;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

const DOOR: &str = "/openai/v1/audio/transcriptions";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Adapter {
    OpenAi,
    WhisperCpp,
}

impl Adapter {
    fn path(self) -> &'static str {
        match self {
            Self::OpenAi => "/audio/transcriptions",
            Self::WhisperCpp => "/inference",
        }
    }
}

/// What the fake upstream saw of one call.
#[derive(Clone, Debug)]
struct Seen {
    path: String,
    authorization: Option<String>,
    /// (name, is a file, value or the file's length)
    fields: Vec<(String, bool, String)>,
    file_name_ok: bool,
}

impl Seen {
    fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(n, _, _)| n == name)
            .map(|(_, _, v)| v.as_str())
    }
}

#[derive(Clone)]
struct Fake {
    adapter: Adapter,
    seen: Arc<Mutex<Vec<Seen>>>,
    /// A refusal to answer with, as (status, body), instead of a transcript.
    refuse: Arc<Mutex<Option<(u16, &'static str)>>>,
}

async fn upstream(State(fake): State<Fake>, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let parts = parse(content_type, &body).unwrap_or_default();
    let fields: Vec<(String, bool, String)> = parts
        .iter()
        .map(|p| {
            let value = if p.is_file {
                p.data.len().to_string()
            } else {
                String::from_utf8_lossy(&p.data).into_owned()
            };
            (p.name.clone(), p.is_file, value)
        })
        .collect();
    let text = String::from_utf8_lossy(&body);
    let seen = Seen {
        path: uri.path().to_owned(),
        authorization: headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
        fields,
        file_name_ok: text.contains("filename=\"audio.wav\"") && !text.contains("secret-name"),
    };
    let verbose = seen.field("response_format") == Some("verbose_json");
    fake.seen.lock().await.push(seen);
    if let Some((status, body)) = *fake.refuse.lock().await {
        return (
            StatusCode::from_u16(status).unwrap(),
            [("content-type", "application/json")],
            body,
        )
            .into_response();
    }
    let answer = match (fake.adapter, verbose) {
        (Adapter::OpenAi, false) => json!({"text": " Hello world."}),
        (Adapter::OpenAi, true) => {
            json!({"task": "transcribe", "language": "english", "duration": 99.0,
            "text": " Hello world.", "segments": [{"id": 0, "seek": 0, "start": 0.0, "end": 1.2, "text": " Hello world."}]})
        }
        (Adapter::WhisperCpp, false) => json!({"text": " Hello world.\n"}),
        (Adapter::WhisperCpp, true) => {
            json!({"task": "transcribe", "language": "en", "duration": 99.0,
            "text": " Hello world.\n", "segments": [{"id": 0, "text": " Hello world.", "start": 0.0, "end": 1.2}]})
        }
    };
    ([("content-type", "application/json")], answer.to_string()).into_response()
}

async fn fake(adapter: Adapter) -> (Fake, String) {
    let fake = Fake {
        adapter,
        seen: Arc::default(),
        refuse: Arc::default(),
    };
    let app = axum::Router::new()
        .fallback(upstream)
        .with_state(fake.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (fake, base)
}

fn transcriber(adapter: Adapter, base: &str) -> Arc<dyn Transcriber> {
    let upstream = Upstream::new(
        "stub".to_owned(),
        base,
        Some("speech-key".to_owned()),
        "openai".to_owned(),
        Duration::from_secs(10),
    )
    .unwrap();
    match adapter {
        Adapter::OpenAi => Arc::new(OpenAiAudio::new(upstream)),
        Adapter::WhisperCpp => Arc::new(WhisperCpp::new(upstream)),
    }
}

fn speech_models() -> Vec<ModelEntry> {
    let mut speech = entry("m-speech", "whisper-test", &["audio"]);
    speech.extras.kind = ModelKind::Transcription;
    vec![speech, entry("m-json", "json-model", &["text"])]
}

/// A mono 8 kHz 16-bit WAV file of `millis` milliseconds.
fn wav(millis: u32) -> Vec<u8> {
    let frames = 8 * millis;
    let size = frames * 2;
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + size).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&8000_u32.to_le_bytes());
    out.extend_from_slice(&16_000_u32.to_le_bytes());
    out.extend_from_slice(&2_u16.to_le_bytes());
    out.extend_from_slice(&16_u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&size.to_le_bytes());
    out.resize(out.len() + size as usize, 0);
    out
}

struct World {
    harness: Harness,
    fake: Fake,
    billing: Arc<FakeBilling>,
    log: Arc<MemoryUsageSink>,
}

/// A gateway whose usage goes to the debit queue, as in production, in front of the fake upstream.
async fn world(adapter: Adapter, options: impl FnOnce(&mut Options)) -> World {
    let (fake, base) = fake(adapter).await;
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
    let mut set = Options {
        usage: Some(Arc::new(DebitingSink::new(log.clone(), queue))),
        pipelines: Some(pipelines),
        models: Some(speech_models()),
        transcribers: HashMap::from([("stub".to_owned(), transcriber(adapter, &base))]),
        ..Options::default()
    };
    options(&mut set);
    World {
        harness: start(set).await,
        fake,
        billing,
        log,
    }
}

fn form(fields: &[(&str, &str)], file: Option<&[u8]>) -> (String, Vec<u8>) {
    let mut writer = FormWriter::new();
    if let Some(file) = file {
        // A caller's file name must never reach the upstream.
        writer.file("file", "secret-name.wav", "audio/wav", file);
    }
    for (name, value) in fields {
        writer.text(name, value);
    }
    let (content_type, body) = writer.finish();
    (content_type, body.to_vec())
}

impl World {
    async fn call(&self, fields: &[(&str, &str)], file: Option<&[u8]>) -> reqwest::Response {
        let (content_type, body) = form(fields, file);
        self.harness
            .client
            .post(format!("{}{DOOR}", self.harness.base))
            .header("x-edge-verified", "1")
            .header("x-account-id", "acc_speech")
            .header("x-edge-kind", "phone")
            .header("content-type", content_type)
            .body(body)
            .send()
            .await
            .unwrap()
    }

    async fn upstream_calls(&self) -> usize {
        self.fake.seen.lock().await.len()
    }

    async fn debits(&self, count: usize) -> Vec<MeteredUsage> {
        for _ in 0..300 {
            let recorded = self.billing.recorded().await;
            if recorded.len() >= count {
                return recorded;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.billing.recorded().await
    }

    /// Give a debit that must not happen time to happen.
    async fn nothing_was_billed(&self) {
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(self.log.events().await.is_empty(), "no usage event");
        assert!(self.billing.recorded().await.is_empty(), "no debit");
    }
}

const BOTH: [Adapter; 2] = [Adapter::OpenAi, Adapter::WhisperCpp];

#[tokio::test]
async fn a_transcription_is_answered_debited_in_seconds_and_told_its_billing_id() {
    for adapter in BOTH {
        let w = world(adapter, |_| {}).await;
        let response = w.call(&[("model", "m-speech")], Some(&wav(2_300))).await;
        assert_eq!(response.status(), 200, "{adapter:?}");
        assert_eq!(response.headers()["content-type"], "application/json");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["text"], "Hello world.", "{adapter:?}");
        assert_eq!(body["usage"]["type"], "duration");
        assert_eq!(body["usage"]["seconds"], 3, "2.3 s are billed as 3");
        let billing_id = body["usage"]["billing_id"].as_str().unwrap().to_owned();
        common::assert_billing_id_form(&billing_id);

        // The upstream got the gateway's own form: its file name, its key, the provider's model name, never the caller's file name.
        let seen = w.fake.seen.lock().await.clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].path, adapter.path());
        assert_eq!(seen[0].authorization.as_deref(), Some("Bearer speech-key"));
        assert!(seen[0].file_name_ok, "{:?}", seen[0]);
        assert_eq!(seen[0].field("response_format"), Some("json"));
        match adapter {
            Adapter::OpenAi => assert_eq!(seen[0].field("model"), Some("whisper-test")),
            Adapter::WhisperCpp => {
                assert!(seen[0].field("model").is_none());
                assert_eq!(seen[0].field("language"), Some("auto"));
                assert!(seen[0].field("detect_language").is_none());
            }
        }

        // One usage event: the facts, no text, no audio. And one debit: `audio.seconds`, the seconds, the model.
        let events = w.log.wait_for(1).await;
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.event_id, billing_id);
        assert_eq!(event.operation, "transcription");
        assert_eq!(event.account_id, "acc_speech");
        assert_eq!(
            (event.audio_ms, event.billed_seconds),
            (Some(2_300), Some(3))
        );
        assert_eq!(
            (
                event.prompt_tokens,
                event.completion_tokens,
                event.total_tokens
            ),
            (0, 0, 0)
        );
        let record = serde_json::to_string(event).unwrap();
        assert!(!record.contains("Hello"), "no text in the record: {record}");
        let debits = w.debits(1).await;
        assert_eq!(debits.len(), 1, "{debits:?}");
        assert_eq!(debits[0].event_id, format!("{billing_id}:seconds"));
        assert_eq!(debits[0].meter, "audio.seconds");
        assert_eq!(debits[0].quantity, 3);
        assert_eq!(
            debits[0].dimensions,
            [("model".to_owned(), "m-speech".to_owned())]
        );
        assert_eq!(debits[0].owner, "acc_speech");
    }
}

#[tokio::test]
async fn the_seconds_are_rounded_up_and_an_exact_second_is_not() {
    let w = world(Adapter::OpenAi, |_| {}).await;
    for (millis, seconds) in [(1_000_u32, 1_u64), (1_001, 2), (120, 1), (4_000, 4)] {
        let body: Value = w
            .call(&[("model", "m-speech")], Some(&wav(millis)))
            .await
            .json()
            .await
            .unwrap();
        assert_eq!(body["usage"]["seconds"], seconds, "{millis} ms");
    }
    let debits = w.debits(4).await;
    let mut quantities: Vec<i64> = debits.iter().map(|d| d.quantity).collect();
    quantities.sort_unstable();
    assert_eq!(quantities, [1, 1, 2, 4]);
}

#[tokio::test]
async fn text_and_verbose_json_are_written_by_the_gateway_and_the_length_is_its_own() {
    for adapter in BOTH {
        let w = world(adapter, |_| {}).await;
        let text = w
            .call(
                &[
                    ("model", "m-speech"),
                    ("response_format", "text"),
                    ("language", "en"),
                ],
                Some(&wav(1_500)),
            )
            .await;
        assert_eq!(text.status(), 200);
        assert_eq!(text.headers()["content-type"], "text/plain; charset=utf-8");
        let billing_id = text.headers()["x-billing-id"].to_str().unwrap().to_owned();
        common::assert_billing_id_form(&billing_id);
        assert_eq!(text.text().await.unwrap(), "Hello world.");
        let verbose: Value = w
            .call(
                &[("model", "m-speech"), ("response_format", "verbose_json")],
                Some(&wav(1_500)),
            )
            .await
            .json()
            .await
            .unwrap();
        assert_eq!(verbose["task"], "transcribe");
        assert_eq!(verbose["text"], "Hello world.");
        assert_eq!(
            verbose["duration"], 1.5,
            "the gateway's length, not the upstream's 99"
        );
        assert_eq!(verbose["segments"][0]["end"], 1.2);
        assert_eq!(verbose["usage"]["seconds"], 2);
        assert!(verbose["usage"]["billing_id"].is_string());
        let seen = w.fake.seen.lock().await.clone();
        assert_eq!(seen[0].field("language"), Some("en"));
        assert_eq!(seen[1].field("response_format"), Some("verbose_json"));
        assert!(
            w.log
                .wait_for(2)
                .await
                .iter()
                .any(|e| e.event_id == billing_id)
        );
    }
}

#[tokio::test]
async fn a_refused_balance_never_reaches_the_upstream_and_no_answer_fails_closed() {
    let exhausted: Arc<dyn BudgetSource> = Arc::new(FixedBudget(Ok(BudgetDecision::Exhausted)));
    let unknown: Arc<dyn BudgetSource> = Arc::new(FixedBudget(Err(BudgetUnavailable)));
    let allowed: Arc<dyn BudgetSource> = Arc::new(FixedBudget(Ok(BudgetDecision::Allowed)));
    for adapter in BOTH {
        for (source, want, code) in [
            (exhausted.clone(), 402, "budget_exhausted"),
            (unknown.clone(), 503, "budget_unavailable"),
            (allowed.clone(), 200, ""),
        ] {
            let w = world(adapter, |o| o.budget = Some((BudgetMode::Enforce, source))).await;
            let response = w.call(&[("model", "m-speech")], Some(&wav(1_000))).await;
            assert_eq!(response.status(), want, "{adapter:?}");
            if want == 200 {
                assert_eq!(w.upstream_calls().await, 1);
                continue;
            }
            let body: Value = response.json().await.unwrap();
            assert_eq!(body["error"]["code"], code);
            assert_eq!(
                w.upstream_calls().await,
                0,
                "a refused call never reaches the upstream"
            );
            w.nothing_was_billed().await;
        }
    }
}

#[tokio::test]
async fn audio_over_the_seconds_limit_and_a_body_over_the_size_limit_are_refused_before_the_upstream()
 {
    let w = world(Adapter::OpenAi, |o| {
        o.speech = SpeechSettings {
            max_seconds: 2,
            max_body_bytes: 64 * 1024,
        };
    })
    .await;
    let long = w.call(&[("model", "m-speech")], Some(&wav(2_001))).await;
    assert_eq!(long.status(), 413);
    let body: Value = long.json().await.unwrap();
    assert_eq!(body["error"]["code"], "audio_too_long");
    assert_eq!(body["error"]["param"], "file");
    // Exactly at the limit passes.
    assert_eq!(
        w.call(&[("model", "m-speech")], Some(&wav(2_000)))
            .await
            .status(),
        200
    );
    // A body over the size limit is refused whatever it holds.
    let big = w.call(&[("model", "m-speech")], Some(&wav(5_000))).await;
    assert_eq!(big.status(), 413);
    assert_eq!(
        w.upstream_calls().await,
        1,
        "only the call at the limit went upstream"
    );
}

#[tokio::test]
async fn a_request_that_cannot_be_measured_or_read_is_a_400_that_says_why() {
    let w = world(Adapter::OpenAi, |_| {}).await;
    let ogg = w
        .call(
            &[("model", "m-speech")],
            Some(b"OggS\0\x02\0\0\0\0\0\0\0\0"),
        )
        .await;
    assert_eq!(ogg.status(), 400);
    let body: Value = ogg.json().await.unwrap();
    assert_eq!(body["error"]["code"], "unsupported_audio_format");
    assert!(body["error"]["message"].as_str().unwrap().contains("WAV"));
    assert_eq!(body["error"]["type"], "invalid_request_error");

    // (the fields, whether a file is sent, the code)
    type Case<'a> = (&'a [(&'a str, &'a str)], bool, &'a str);
    let cases: [Case; 6] = [
        (
            &[("model", "m-speech"), ("response_format", "srt")],
            true,
            "unsupported_response_format",
        ),
        (
            &[("model", "m-speech"), ("prompt", "p")],
            true,
            "unsupported_parameter",
        ),
        (
            &[("model", "m-speech"), ("stream", "true")],
            true,
            "unsupported_parameter",
        ),
        (
            &[("model", "m-speech"), ("language", "French")],
            true,
            "invalid_language",
        ),
        (&[("model", "m-speech")], false, "missing_field"),
        (&[], true, "missing_field"),
    ];
    let good = wav(1_000);
    for (fields, with_file, code) in cases {
        let response = w.call(fields, with_file.then_some(good.as_slice())).await;
        assert_eq!(response.status(), 400, "{code}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], code);
    }
    // Not a form at all.
    let json = w
        .harness
        .post(DOOR, &json!({"model": "m-speech"}))
        .send()
        .await
        .unwrap();
    assert_eq!(json.status(), 400);
    assert_eq!(w.upstream_calls().await, 0);
    w.nothing_was_billed().await;
}

#[tokio::test]
async fn the_model_the_caller_and_the_path_are_checked() {
    let w = world(Adapter::OpenAi, |_| {}).await;
    // A text model is not served here.
    let text_model = w.call(&[("model", "m-json")], Some(&wav(1_000))).await;
    assert_eq!(text_model.status(), 400);
    let body: Value = text_model.json().await.unwrap();
    assert_eq!(body["error"]["code"], "endpoint_not_supported_for_model");
    assert_eq!(
        w.call(&[("model", "nope")], Some(&wav(1_000)))
            .await
            .status(),
        404
    );
    // No identity is a 401 whatever the body.
    let (content_type, body) = form(&[("model", "m-speech")], Some(&wav(1_000)));
    let anonymous = w
        .harness
        .client
        .post(format!("{}{DOOR}", w.harness.base))
        .header("content-type", content_type)
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);
    // The text routes are not mounted without a prefix, and neither is this one.
    let bare = w
        .harness
        .client
        .post(format!("{}/v1/audio/transcriptions", w.harness.base))
        .send()
        .await
        .unwrap();
    assert_eq!(bare.status(), 404);
    // A speech model is not a text model.
    let responses = w
        .harness
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-speech", "input": "hi"}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(responses.status(), 400);
    assert_eq!(w.upstream_calls().await, 0);
}

#[tokio::test]
async fn an_upstream_refusal_goes_back_as_the_text_doors_send_one_and_is_not_billed() {
    for adapter in BOTH {
        let w = world(adapter, |_| {}).await;
        for (status, body, code) in [
            (400, r#"{"error":"failed to read audio data"}"#, None),
            (
                429,
                r#"{"error":{"message":"Rate limit reached","type":"requests","code":"rate_limit_exceeded"}}"#,
                Some("rate_limit_exceeded"),
            ),
            (500, "<html>boom</html>", None),
        ] {
            *w.fake.refuse.lock().await = Some((status, body));
            let response = w.call(&[("model", "m-speech")], Some(&wav(1_000))).await;
            assert_eq!(response.status(), status, "{adapter:?}");
            assert_eq!(response.headers()["content-type"], "application/json");
            let answer: Value = response.json().await.unwrap();
            assert!(answer["error"]["message"].is_string(), "{answer}");
            assert!(answer["error"]["type"].is_string());
            if let Some(code) = code {
                assert_eq!(answer["error"]["code"], code);
            }
        }
        w.nothing_was_billed().await;
    }
}

#[tokio::test]
async fn an_upstream_that_is_down_is_a_502_and_is_not_billed() {
    let w = world(Adapter::OpenAi, |o| {
        // A port nothing listens on.
        o.transcribers = HashMap::from([(
            "stub".to_owned(),
            transcriber(Adapter::OpenAi, "http://127.0.0.1:9"),
        )]);
    })
    .await;
    let response = w.call(&[("model", "m-speech")], Some(&wav(1_000))).await;
    assert_eq!(response.status(), 502);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "provider_unavailable");
    w.nothing_was_billed().await;
}

#[tokio::test]
async fn a_gateway_that_only_logs_usage_has_no_billing_id_and_the_model_list_names_the_speech_model()
 {
    let (fake, base) = fake(Adapter::OpenAi).await;
    let harness = start(Options {
        models: Some(speech_models()),
        transcribers: HashMap::from([("stub".to_owned(), transcriber(Adapter::OpenAi, &base))]),
        ..Options::default()
    })
    .await;
    let (content_type, body) = form(&[("model", "m-speech")], Some(&wav(1_000)));
    let response = harness
        .client
        .post(format!("{}{DOOR}", harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", "acc")
        .header("x-edge-kind", "phone")
        .header("content-type", content_type)
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let answer: Value = response.json().await.unwrap();
    assert!(
        answer["usage"].get("billing_id").is_none(),
        "left out, never null: {answer}"
    );
    assert_eq!(answer["usage"]["seconds"], 1);
    assert_eq!(fake.seen.lock().await.len(), 1);
    // The usage record of a log-only gateway still has the audio's facts.
    let events = harness.usage.wait_for(1).await;
    assert_eq!(events[0].billed_seconds, Some(1));

    let models: Value = harness
        .client
        .get(format!("{}/openai/v1/models", harness.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let speech = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "m-speech")
        .unwrap();
    assert_eq!(speech["architecture"]["input_modalities"], json!(["audio"]));
    // A gateway with only a speech provider is ready.
    let ready = harness
        .client
        .get(format!("{}/readyz", harness.base))
        .send()
        .await
        .unwrap();
    assert_eq!(ready.status(), 200);
}

#[tokio::test]
async fn the_port_takes_raw_pcm_for_the_live_session_of_the_next_slice() {
    for adapter in BOTH {
        let (fake, base) = fake(adapter).await;
        let transcriber = transcriber(adapter, &base);
        let transcript = transcriber
            .transcribe(TranscribeRequest {
                audio: Audio::Pcm16kMono(Bytes::from(vec![0_u8; 32_000])),
                model: "whisper-test".into(),
                language: Some("fr".into()),
                segments: true,
                headers: Vec::new(),
            })
            .await
            .unwrap();
        assert_eq!(transcript.text, "Hello world.");
        assert_eq!(transcript.segments.len(), 1);
        let seen = fake.seen.lock().await.clone();
        // The upstream got a WAV file of the samples: 44 bytes of header and the 32,000 bytes of PCM.
        assert_eq!(
            seen[0].fields[0],
            ("file".to_owned(), true, "32044".to_owned())
        );
        assert_eq!(seen[0].field("language"), Some("fr"));

        *fake.refuse.lock().await = Some((
            401,
            r#"{"error":{"message":"bad key","type":"invalid_request_error"}}"#,
        ));
        let refused = transcriber
            .transcribe(TranscribeRequest {
                audio: Audio::Pcm16kMono(Bytes::from(vec![0_u8; 320])),
                model: "m".into(),
                language: None,
                segments: false,
                headers: Vec::new(),
            })
            .await;
        assert!(matches!(
            refused,
            Err(TranscribeError::Refused { status: 401, .. })
        ));
    }
}

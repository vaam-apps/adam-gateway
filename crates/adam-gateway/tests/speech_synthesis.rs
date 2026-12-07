//! Text to speech: `POST /openai/v1/audio/speech` in front of a fake upstream that speaks OpenAI's speech API. The door's
//! budget gate, its limits, its debit (`tts.characters`), its `x-billing-id`, its refusals, the audio forwarded as it arrives,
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
use adam_gateway::provider_openai_speech::OpenAiSpeech;
use adam_gateway::synthesis::SynthesisSettings;
use adam_gateway::synthesize::{AudioFormat, SynthesizeError, SynthesizeRequest, Synthesizer};
use adam_gateway::telemetry::Pipelines;
use adam_gateway::testkit::{FixedBudget, MemoryUsageSink};
use adam_gateway::transcribe::Upstream;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use common::{Harness, Options, entry, start};
use opentelemetry_sdk::logs::InMemoryLogExporter;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Notify};

const DOOR: &str = "/openai/v1/audio/speech";
/// What the fake upstream says, in two chunks.
const FIRST: &[u8] = b"ID3-first-chunk-";
const SECOND: &[u8] = b"second-chunk";

/// What the fake upstream does with a call.
#[derive(Clone)]
enum Mode {
    /// The audio, in two chunks.
    Audio,
    /// A refusal with this status and body.
    Refuse(u16, &'static str),
    /// A 200 that is JSON (a native API's answer, not audio).
    Json200,
    /// A 200 with no body.
    Empty,
    /// One chunk, then the connection breaks.
    Cut,
    /// One chunk, then the second only when the test says so.
    Gated,
    /// `n` chunks of 1,000 bytes, 100 ms apart.
    Slow(usize),
    /// `n` bytes in one chunk.
    Big(usize),
}

/// What the fake upstream saw of one call: the path, the authorization header, the JSON body.
type Seen = (String, Option<String>, Value);

#[derive(Clone)]
struct Fake {
    seen: Arc<Mutex<Vec<Seen>>>,
    mode: Arc<Mutex<Mode>>,
    gate: Arc<Notify>,
}

async fn upstream(State(fake): State<Fake>, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    fake.seen.lock().await.push((
        uri.path().to_owned(),
        headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
        json,
    ));
    let mode = fake.mode.lock().await.clone();
    let gate = Arc::clone(&fake.gate);
    // The upstream's own content type is not the gateway's: OpenAI says `application/octet-stream`.
    let audio =
        |stream: Body| ([("content-type", "application/octet-stream")], stream).into_response();
    match mode {
        Mode::Refuse(status, body) => (
            StatusCode::from_u16(status).unwrap(),
            [("content-type", "application/json")],
            body,
        )
            .into_response(),
        Mode::Json200 => (
            [("content-type", "application/json")],
            json!({"audio": "AAAA", "output_format": "mp3"}).to_string(),
        )
            .into_response(),
        Mode::Empty => audio(Body::empty()),
        Mode::Audio => audio(Body::from_stream(async_stream::stream! {
            yield Ok::<_, std::io::Error>(Bytes::from_static(FIRST));
            tokio::time::sleep(Duration::from_millis(20)).await;
            yield Ok(Bytes::from_static(SECOND));
        })),
        Mode::Cut => audio(Body::from_stream(async_stream::stream! {
            yield Ok::<_, std::io::Error>(Bytes::from_static(FIRST));
            tokio::time::sleep(Duration::from_millis(20)).await;
            yield Err(std::io::Error::other("broken"));
        })),
        Mode::Gated => audio(Body::from_stream(async_stream::stream! {
            yield Ok::<_, std::io::Error>(Bytes::from_static(FIRST));
            gate.notified().await;
            yield Ok(Bytes::from_static(SECOND));
        })),
        Mode::Slow(n) => audio(Body::from_stream(async_stream::stream! {
            for _ in 0..n {
                yield Ok::<_, std::io::Error>(Bytes::from(vec![7_u8; 1000]));
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })),
        Mode::Big(n) => audio(Body::from(vec![7_u8; n])),
    }
}

async fn fake() -> (Fake, String) {
    let fake = Fake {
        seen: Arc::default(),
        mode: Arc::new(Mutex::new(Mode::Audio)),
        gate: Arc::default(),
    };
    let app = axum::Router::new()
        .fallback(upstream)
        .with_state(fake.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (fake, base)
}

fn synthesizer(base: &str) -> Arc<dyn Synthesizer> {
    let upstream = Upstream::new(
        "stub".to_owned(),
        base,
        Some("tts-key".to_owned()),
        "openai".to_owned(),
        Duration::from_secs(10),
    )
    .unwrap();
    Arc::new(OpenAiSpeech::new(upstream))
}

fn models() -> Vec<ModelEntry> {
    let mut speech = entry("m-tts", "tts-test", &["text"]);
    speech.extras.kind = ModelKind::Speech;
    speech.output_modalities = vec!["audio".to_owned()];
    speech.extras.voices = vec!["alloy".to_owned(), "nova".to_owned()];
    speech.extras.default_voice = Some("alloy".to_owned());
    let mut open = entry("m-open", "open-test", &["text"]);
    open.extras.kind = ModelKind::Speech;
    let mut transcription = entry("m-asr", "asr-test", &["audio"]);
    transcription.extras.kind = ModelKind::Transcription;
    vec![
        speech,
        open,
        transcription,
        entry("m-json", "json-model", &["text"]),
    ]
}

struct World {
    harness: Harness,
    fake: Fake,
    billing: Arc<FakeBilling>,
    log: Arc<MemoryUsageSink>,
}

/// A gateway whose usage goes to the debit queue, as in production, in front of the fake upstream.
async fn world(options: impl FnOnce(&mut Options)) -> World {
    let (fake, base) = fake().await;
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
        models: Some(models()),
        synthesizers: HashMap::from([("stub".to_owned(), synthesizer(&base))]),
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

impl World {
    fn request(&self, body: &Value) -> reqwest::RequestBuilder {
        self.harness
            .client
            .post(format!("{}{DOOR}", self.harness.base))
            .header("x-edge-verified", "1")
            .header("x-account-id", "acc_speech")
            .header("x-edge-kind", "phone")
            .json(body)
    }

    async fn call(&self, body: &Value) -> reqwest::Response {
        self.request(body).send().await.unwrap()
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
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(self.log.events().await.is_empty(), "no usage event");
        assert!(self.billing.recorded().await.is_empty(), "no debit");
    }
}

#[tokio::test]
async fn text_is_spoken_debited_in_characters_and_told_its_billing_id() {
    let w = world(|_| {}).await;
    // 10 characters (Unicode scalar values): more bytes, fewer than UTF-16 units would be for the emoji's pair.
    let input = "Héllo 你好 🎉";
    assert_eq!(input.chars().count(), 10);
    assert!(input.len() > 10 && input.encode_utf16().count() == 11);
    let response = w
        .call(&json!({"model": "m-tts", "input": input, "voice": "nova", "speed": 1.5}))
        .await;
    assert_eq!(response.status(), 200);
    // The gateway names the type from the format, and not from the upstream's `application/octet-stream`.
    assert_eq!(response.headers()["content-type"], "audio/mpeg");
    let billing_id = response.headers()["x-billing-id"]
        .to_str()
        .unwrap()
        .to_owned();
    common::assert_billing_id_form(&billing_id);
    let audio = response.bytes().await.unwrap();
    assert_eq!(&audio[..], [FIRST, SECOND].concat());

    // The upstream got the gateway's own JSON: the provider's model name, its key, the text as given, the format asked for.
    let seen = w.fake.seen.lock().await.clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "/audio/speech");
    assert_eq!(seen[0].1.as_deref(), Some("Bearer tts-key"));
    assert_eq!(
        seen[0].2,
        json!({"model": "tts-test", "input": input, "voice": "nova", "response_format": "mp3", "speed": 1.5})
    );

    // One usage event: the facts, no text, no audio. And one debit: `tts.characters`, the characters, the model.
    let events = w.log.wait_for(1).await;
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event.event_id, billing_id);
    assert_eq!(event.operation, "speech");
    assert_eq!(event.account_id, "acc_speech");
    assert_eq!(event.input_chars, Some(10));
    assert_eq!(event.audio_bytes, Some((FIRST.len() + SECOND.len()) as u64));
    assert_eq!(event.voice.as_deref(), Some("nova"));
    assert_eq!(
        (
            event.prompt_tokens,
            event.completion_tokens,
            event.billed_seconds
        ),
        (0, 0, None)
    );
    let record = serde_json::to_string(event).unwrap();
    assert!(!record.contains("llo"), "no text in the record: {record}");
    assert!(!record.contains("ID3"), "no audio in the record: {record}");
    let debits = w.debits(1).await;
    assert_eq!(debits.len(), 1, "{debits:?}");
    assert_eq!(debits[0].event_id, format!("{billing_id}:characters"));
    assert_eq!(debits[0].meter, "tts.characters");
    assert_eq!(debits[0].quantity, 10);
    assert_eq!(
        debits[0].dimensions,
        [("model".to_owned(), "m-tts".to_owned())]
    );
    assert_eq!(debits[0].owner, "acc_speech");
}

#[tokio::test]
async fn the_characters_are_scalar_values_whatever_the_script() {
    let w = world(|_| {}).await;
    for (input, chars) in [
        ("a", 1_i64),
        ("é", 1),
        ("e\u{301}", 2),
        ("你好", 2),
        ("🎉🎉", 2),
        ("👨‍👩‍👧", 5),
        ("Ça va ? Très bien, merci.", 25),
    ] {
        assert_eq!(input.chars().count() as i64, chars, "{input}");
        assert_eq!(
            w.call(&json!({"model": "m-tts", "input": input}))
                .await
                .status(),
            200
        );
    }
    let mut quantities: Vec<i64> = w.debits(7).await.iter().map(|d| d.quantity).collect();
    quantities.sort_unstable();
    assert_eq!(quantities, [1, 1, 2, 2, 2, 5, 25]);
}

#[tokio::test]
async fn each_format_is_passed_on_and_answered_with_its_own_content_type() {
    let w = world(|_| {}).await;
    for (format, content_type) in [
        ("mp3", "audio/mpeg"),
        ("opus", "audio/opus"),
        ("aac", "audio/aac"),
        ("flac", "audio/flac"),
        ("wav", "audio/wav"),
        ("pcm", "audio/pcm"),
    ] {
        let response = w
            .call(&json!({"model": "m-tts", "input": "hi", "response_format": format}))
            .await;
        assert_eq!(response.status(), 200, "{format}");
        assert_eq!(response.headers()["content-type"], content_type);
        let _ = response.bytes().await.unwrap();
    }
    let seen = w.fake.seen.lock().await.clone();
    let sent: Vec<&str> = seen
        .iter()
        .map(|s| s.2["response_format"].as_str().unwrap())
        .collect();
    assert_eq!(sent, ["mp3", "opus", "aac", "flac", "wav", "pcm"]);
}

#[tokio::test]
async fn the_voice_is_the_callers_else_the_models_default_and_a_listed_model_refuses_another() {
    let w = world(|_| {}).await;
    assert_eq!(
        w.call(&json!({"model": "m-tts", "input": "hi"}))
            .await
            .status(),
        200
    );
    // A model that lists no voice and has no default sends none.
    assert_eq!(
        w.call(&json!({"model": "m-open", "input": "hi", "voice": "anything-1.x"}))
            .await
            .status(),
        200
    );
    assert_eq!(
        w.call(&json!({"model": "m-open", "input": "hi"}))
            .await
            .status(),
        200
    );
    let seen = w.fake.seen.lock().await.clone();
    assert_eq!(seen[0].2["voice"], "alloy", "the default");
    assert_eq!(seen[1].2["voice"], "anything-1.x");
    assert!(seen[2].2.get("voice").is_none());

    let before = w.upstream_calls().await;
    for (voice, code) in [("echo", "invalid_voice"), ("a b", "invalid_voice")] {
        let response = w
            .call(&json!({"model": "m-tts", "input": "hi", "voice": voice}))
            .await;
        assert_eq!(response.status(), 400);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], code);
        assert_eq!(body["error"]["param"], "voice");
    }
    assert_eq!(w.upstream_calls().await, before);
    // The record of an unnamed voice has the default; of none, no voice.
    let events = w.log.wait_for(3).await;
    let voices: Vec<Option<&str>> = events.iter().map(|e| e.voice.as_deref()).collect();
    assert!(voices.contains(&Some("alloy")) && voices.contains(&None));
}

#[tokio::test]
async fn a_refused_balance_never_reaches_the_upstream_and_no_answer_fails_closed() {
    let exhausted: Arc<dyn BudgetSource> = Arc::new(FixedBudget(Ok(BudgetDecision::Exhausted)));
    let unknown: Arc<dyn BudgetSource> = Arc::new(FixedBudget(Err(BudgetUnavailable)));
    let allowed: Arc<dyn BudgetSource> = Arc::new(FixedBudget(Ok(BudgetDecision::Allowed)));
    for (source, want, code) in [
        (exhausted, 402, "budget_exhausted"),
        (unknown, 503, "budget_unavailable"),
        (allowed, 200, ""),
    ] {
        let w = world(|o| o.budget = Some((BudgetMode::Enforce, source))).await;
        let response = w.call(&json!({"model": "m-tts", "input": "hi"})).await;
        assert_eq!(response.status(), want);
        if want == 200 {
            let _ = response.bytes().await.unwrap();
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

#[tokio::test]
async fn a_text_over_the_character_limit_is_refused_before_the_upstream_and_counts_characters_not_bytes()
 {
    let w = world(|o| {
        o.synthesis = SynthesisSettings {
            max_input_chars: 5,
            ..SynthesisSettings::default()
        };
    })
    .await;
    // Five characters of three bytes each pass; six do not.
    let five = w
        .call(&json!({"model": "m-tts", "input": "你好你好你"}))
        .await;
    assert_eq!(five.status(), 200);
    let _ = five.bytes().await.unwrap();
    let six = w
        .call(&json!({"model": "m-tts", "input": "你好你好你好"}))
        .await;
    assert_eq!(six.status(), 400);
    let body: Value = six.json().await.unwrap();
    assert_eq!(body["error"]["code"], "input_too_long");
    assert_eq!(body["error"]["param"], "input");
    assert!(
        !body.to_string().contains('你'),
        "no text in the refusal: {body}"
    );
    // A body far over what five characters can need is refused whatever it holds.
    let huge = w
        .call(&json!({"model": "m-tts", "input": "x".repeat(20_000)}))
        .await;
    assert_eq!(huge.status(), 413);
    assert_eq!(
        w.upstream_calls().await,
        1,
        "only the text at the limit went upstream"
    );
    assert_eq!(w.debits(1).await.len(), 1);
}

#[tokio::test]
async fn a_request_that_cannot_be_read_is_a_400_that_says_why_and_costs_nothing() {
    let w = world(|_| {}).await;
    let cases: [(Value, &str); 10] = [
        (json!({"model": "m-tts"}), "missing_field"),
        (json!({"input": "hi"}), "missing_field"),
        (json!({"model": "m-tts", "input": ""}), "empty_input"),
        (json!({"model": "m-tts", "input": 3}), "invalid_parameter"),
        (
            json!({"model": "m-tts", "input": "hi", "instructions": "gently"}),
            "unsupported_parameter",
        ),
        (
            json!({"model": "m-tts", "input": "hi", "stream_format": "sse"}),
            "unsupported_parameter",
        ),
        (
            json!({"model": "m-tts", "input": "hi", "response_format": "ogg"}),
            "unsupported_response_format",
        ),
        (
            json!({"model": "m-tts", "input": "hi", "speed": 9}),
            "invalid_parameter",
        ),
        (
            json!({"model": "m-tts", "input": "hi", "voice": {"id": "voice_1"}}),
            "invalid_parameter",
        ),
        (json!([1, 2]), "invalid_json"),
    ];
    for (body, code) in cases {
        let response = w.call(&body).await;
        assert_eq!(response.status(), 400, "{code}");
        let answer: Value = response.json().await.unwrap();
        assert_eq!(answer["error"]["code"], code);
        assert_eq!(answer["error"]["type"], "invalid_request_error");
    }
    let not_json = w
        .harness
        .client
        .post(format!("{}{DOOR}", w.harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", "acc_speech")
        .header("x-edge-kind", "phone")
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(not_json.status(), 400);
    assert_eq!(w.upstream_calls().await, 0);
    w.nothing_was_billed().await;
}

#[tokio::test]
async fn the_model_the_caller_and_the_path_are_checked_and_each_kind_has_its_own_door() {
    let w = world(|_| {}).await;
    for model in ["m-json", "m-asr"] {
        let refused = w.call(&json!({"model": model, "input": "hi"})).await;
        assert_eq!(refused.status(), 400, "{model}");
        let body: Value = refused.json().await.unwrap();
        assert_eq!(body["error"]["code"], "endpoint_not_supported_for_model");
    }
    assert_eq!(
        w.call(&json!({"model": "nope", "input": "hi"}))
            .await
            .status(),
        404
    );
    // No identity is a 401 whatever the body.
    let anonymous = w
        .harness
        .client
        .post(format!("{}{DOOR}", w.harness.base))
        .json(&json!({"model": "m-tts", "input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);
    // Only under the OpenAI surface prefix.
    let bare = w
        .harness
        .client
        .post(format!("{}/v1/audio/speech", w.harness.base))
        .send()
        .await
        .unwrap();
    assert_eq!(bare.status(), 404);
    // A speech model is refused by the text doors and by the transcription door.
    for (path, body) in [
        (
            "/openai/v1/responses",
            json!({"model": "m-tts", "input": "hi"}),
        ),
        (
            "/openai/v1/chat/completions",
            json!({"model": "m-tts", "messages": [{"role": "user", "content": "hi"}]}),
        ),
        (
            "/anthropic/v1/messages",
            json!({"model": "m-tts", "max_tokens": 8, "messages": [{"role": "user", "content": "hi"}]}),
        ),
    ] {
        let response = w.harness.post(path, &body).send().await.unwrap();
        assert_eq!(response.status(), 400, "{path}");
        let answer: Value = response.json().await.unwrap();
        let text = answer.to_string();
        assert!(
            text.contains("endpoint_not_supported_for_model"),
            "{path}: {text}"
        );
    }
    let mut form = adam_gateway::multipart::FormWriter::new();
    form.text("model", "m-tts");
    form.file("file", "a.wav", "audio/wav", b"RIFF");
    let (content_type, body) = form.finish();
    let transcription = w
        .harness
        .client
        .post(format!("{}/openai/v1/audio/transcriptions", w.harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", "acc_speech")
        .header("x-edge-kind", "phone")
        .header("content-type", content_type)
        .body(body.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(transcription.status(), 400);
    assert_eq!(w.upstream_calls().await, 0);
    w.nothing_was_billed().await;
}

#[tokio::test]
async fn an_upstream_refusal_goes_back_as_the_text_doors_send_one_and_is_not_billed() {
    let w = world(|_| {}).await;
    for (status, body, code) in [
        (
            400,
            r#"{"error":{"message":"bad voice","type":"invalid_request_error","code":"bad_voice"}}"#,
            Some("bad_voice"),
        ),
        (
            422,
            r#"{"detail":[{"loc":["body","response_format"],"msg":"unsupported","type":"value_error"}]}"#,
            None,
        ),
        (
            429,
            r#"{"error":{"message":"Rate limit reached","type":"requests","code":"rate_limit_exceeded"}}"#,
            Some("rate_limit_exceeded"),
        ),
        (500, "<html>boom</html>", None),
    ] {
        *w.fake.mode.lock().await = Mode::Refuse(status, body);
        let response = w.call(&json!({"model": "m-tts", "input": "hi"})).await;
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()["content-type"], "application/json");
        assert!(response.headers().get("x-billing-id").is_none());
        let answer: Value = response.json().await.unwrap();
        assert!(answer["error"]["message"].is_string(), "{answer}");
        assert!(answer["error"]["type"].is_string());
        if let Some(code) = code {
            assert_eq!(answer["error"]["code"], code);
        }
    }
    w.nothing_was_billed().await;
}

#[tokio::test]
async fn an_upstream_that_is_down_or_answers_no_audio_is_a_502_and_is_not_billed() {
    let down = world(|o| {
        // A port nothing listens on.
        o.synthesizers = HashMap::from([("stub".to_owned(), synthesizer("http://127.0.0.1:9"))]);
    })
    .await;
    let response = down.call(&json!({"model": "m-tts", "input": "hi"})).await;
    assert_eq!(response.status(), 502);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "provider_unavailable");
    down.nothing_was_billed().await;

    let w = world(|_| {}).await;
    for mode in [Mode::Json200, Mode::Empty] {
        *w.fake.mode.lock().await = mode;
        let response = w.call(&json!({"model": "m-tts", "input": "hi"})).await;
        assert_eq!(response.status(), 502);
    }
    w.nothing_was_billed().await;
}

#[tokio::test]
async fn the_audio_is_forwarded_as_it_arrives_not_after_the_upstream_has_finished() {
    let w = world(|_| {}).await;
    *w.fake.mode.lock().await = Mode::Gated;
    let mut response = w.call(&json!({"model": "m-tts", "input": "hi"})).await;
    assert_eq!(response.status(), 200);
    // The first chunk is here while the upstream still holds the second back.
    let first = tokio::time::timeout(Duration::from_secs(5), response.chunk())
        .await
        .expect("the first chunk arrives before the upstream is done")
        .unwrap()
        .unwrap();
    assert_eq!(&first[..], FIRST);
    assert!(
        w.log.events().await.is_empty(),
        "not metered before the end"
    );
    w.fake.gate.notify_one();
    let second = response.chunk().await.unwrap().unwrap();
    assert_eq!(&second[..], SECOND);
    assert!(response.chunk().await.unwrap().is_none());
    assert_eq!(w.log.wait_for(1).await[0].audio_bytes, Some(28));
}

#[tokio::test]
async fn an_upstream_that_breaks_off_cuts_the_answer_and_is_not_billed() {
    let w = world(|_| {}).await;
    *w.fake.mode.lock().await = Mode::Cut;
    let response = w.call(&json!({"model": "m-tts", "input": "hi"})).await;
    assert_eq!(response.status(), 200);
    assert!(
        response.bytes().await.is_err(),
        "the caller sees a broken answer, never a complete one"
    );
    w.nothing_was_billed().await;
}

#[tokio::test]
async fn audio_over_the_size_limit_and_a_call_over_the_time_limit_are_cut_and_not_billed() {
    let w = world(|o| {
        o.synthesis = SynthesisSettings {
            max_audio_bytes: 2_500,
            timeout: Duration::from_millis(350),
            ..SynthesisSettings::default()
        };
    })
    .await;
    // At the limit passes.
    *w.fake.mode.lock().await = Mode::Big(2_500);
    let ok = w.call(&json!({"model": "m-tts", "input": "hi"})).await;
    assert_eq!(ok.status(), 200);
    assert_eq!(ok.bytes().await.unwrap().len(), 2_500);
    assert_eq!(w.debits(1).await.len(), 1);

    // One byte over, in the first chunk: no answer at all.
    *w.fake.mode.lock().await = Mode::Big(2_501);
    let big = w.call(&json!({"model": "m-tts", "input": "hi"})).await;
    assert_eq!(big.status(), 502);
    // Over after the answer has started: cut.
    *w.fake.mode.lock().await = Mode::Slow(3);
    let over = w.call(&json!({"model": "m-tts", "input": "hi"})).await;
    assert_eq!(over.status(), 200);
    assert!(over.bytes().await.is_err());
    // Too slow: 10 chunks 100 ms apart cannot end within 350 ms.
    *w.fake.mode.lock().await = Mode::Slow(10);
    let slow = w.call(&json!({"model": "m-tts", "input": "hi"})).await;
    assert_eq!(slow.status(), 200);
    assert!(slow.bytes().await.is_err());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        w.billing.recorded().await.len(),
        1,
        "only the call at the limit was billed"
    );
}

#[tokio::test]
async fn a_caller_who_leaves_early_is_billed_because_the_provider_did_the_work() {
    let w = world(|_| {}).await;
    *w.fake.mode.lock().await = Mode::Slow(8);
    let mut response = w.call(&json!({"model": "m-tts", "input": "bonjour"})).await;
    assert_eq!(response.status(), 200);
    let _ = response.chunk().await.unwrap().unwrap();
    drop(response);
    let debits = w.debits(1).await;
    assert_eq!(debits.len(), 1, "{debits:?}");
    assert_eq!(debits[0].quantity, 7);
    let events = w.log.wait_for(1).await;
    assert!(events[0].audio_bytes.unwrap() < 8_000);
}

#[tokio::test]
async fn a_gateway_that_only_logs_usage_has_no_billing_id_and_lists_the_speech_model() {
    let (fake, base) = fake().await;
    let harness = start(Options {
        models: Some(models()),
        synthesizers: HashMap::from([("stub".to_owned(), synthesizer(&base))]),
        ..Options::default()
    })
    .await;
    let response = harness
        .client
        .post(format!("{}{DOOR}", harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", "acc")
        .header("x-edge-kind", "phone")
        .json(&json!({"model": "m-tts", "input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(
        response.headers().get("x-billing-id").is_none(),
        "left out, never empty"
    );
    let _ = response.bytes().await.unwrap();
    assert_eq!(fake.seen.lock().await.len(), 1);
    // The usage record of a log-only gateway still has the call's facts.
    let events = harness.usage.wait_for(1).await;
    assert_eq!(events[0].input_chars, Some(2));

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
        .find(|m| m["id"] == "m-tts")
        .unwrap();
    assert_eq!(
        speech["architecture"]["output_modalities"],
        json!(["audio"])
    );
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
async fn the_adapter_reads_a_refusal_an_untyped_answer_and_a_json_one() {
    let (fake, base) = fake().await;
    let synthesizer = synthesizer(&base);
    let request = || SynthesizeRequest {
        model: "tts-test".into(),
        input: "hi".into(),
        voice: None,
        format: AudioFormat::Wav,
        speed: None,
        headers: Vec::new(),
    };
    let mut audio = synthesizer.synthesize(request()).await.unwrap();
    let mut got = Vec::new();
    while let Some(chunk) = audio.chunks.next().await.unwrap() {
        got.extend_from_slice(&chunk);
    }
    assert_eq!(got, [FIRST, SECOND].concat());

    *fake.mode.lock().await = Mode::Refuse(401, r#"{"detail":"missing API key"}"#);
    let Err(SynthesizeError::Refused { status, body }) = synthesizer.synthesize(request()).await
    else {
        panic!("a refusal")
    };
    assert_eq!(status, 401);
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert!(body["error"]["message"].is_string());

    *fake.mode.lock().await = Mode::Json200;
    assert!(matches!(
        synthesizer.synthesize(request()).await,
        Err(SynthesizeError::Provider(_))
    ));
}

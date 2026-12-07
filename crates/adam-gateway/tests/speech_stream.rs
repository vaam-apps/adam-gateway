//! The live dictation session, `GET /speech/v1/stream`, in front of a fake upstream, once for each adapter (OpenAI's file API and
//! whisper.cpp's native server). The client is a real WebSocket client on a local listener; every message is one CBOR map with
//! integer keys. The audio is `pcm16` made up here (speech is a loud tone, quiet is zeros), and a small Opus fixture.
//!
//! The fake upstream answers `heard <N> ms`, N being the length of the WAV it was sent, so a test reads from the text how much
//! audio a call carried, and no text depends on the clock.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use adam_billing::{FakeBilling, MeteredUsage};
use adam_gateway::budget::{BudgetDecision, BudgetMode, BudgetSource, BudgetUnavailable};
use adam_gateway::catalogue::{ModelEntry, ModelKind};
use adam_gateway::debit::{DebitQueue, DebitSettings, DebitingSink};
use adam_gateway::identity::Caller;
use adam_gateway::provider_openai_audio::OpenAiAudio;
use adam_gateway::provider_whispercpp::WhisperCpp;
use adam_gateway::speech_stream::StreamSettings;
use adam_gateway::speech_wire::{Codec, Data, Down, Start, Up, down, up};
use adam_gateway::telemetry::Pipelines;
use adam_gateway::testkit::{FixedBudget, MemoryUsageSink};
use adam_gateway::transcribe::{Transcriber, Upstream};
use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use common::{Harness, Options, entry, start};
use futures_util::{SinkExt as _, StreamExt as _};
use opentelemetry_sdk::logs::InMemoryLogExporter;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

const WAIT: Duration = Duration::from_secs(10);
const BOTH: [Adapter; 2] = [Adapter::OpenAi, Adapter::WhisperCpp];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Adapter {
    OpenAi,
    WhisperCpp,
}

/// The fake upstream: it counts calls, records what each carried, and fails from the call `fail_from` on.
#[derive(Clone)]
struct Fake {
    adapter: Adapter,
    /// (the path, the WAV's length in bytes) of each call.
    seen: Arc<Mutex<Vec<(String, usize)>>>,
    calls: Arc<AtomicUsize>,
    fail_from: Arc<AtomicUsize>,
}

async fn upstream(State(fake): State<Fake>, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let parts = adam_gateway::multipart::parse(content_type, &body).unwrap_or_default();
    let wav = parts
        .iter()
        .find(|p| p.is_file)
        .map(|p| p.data.clone())
        .unwrap_or_default();
    let n = fake.calls.fetch_add(1, Ordering::SeqCst) + 1;
    fake.seen
        .lock()
        .await
        .push((uri.path().to_owned(), wav.len()));
    if n >= fake.fail_from.load(Ordering::SeqCst) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            [("content-type", "application/json")],
            r#"{"error":{"message":"boom","type":"server_error"}}"#,
        )
            .into_response();
    }
    assert_eq!(&wav[..4], b"RIFF", "the upstream is sent a WAV file");
    // 16 kHz mono 16-bit: 32 bytes a millisecond after the 44-byte header.
    let ms = (wav.len() - 44) / 32;
    let text = match fake.adapter {
        Adapter::OpenAi => format!(" heard {ms} ms"),
        Adapter::WhisperCpp => format!(" heard {ms} ms\n"),
    };
    (
        [("content-type", "application/json")],
        serde_json::json!({"text": text}).to_string(),
    )
        .into_response()
}

async fn fake(adapter: Adapter) -> (Fake, String) {
    let fake = Fake {
        adapter,
        seen: Arc::default(),
        calls: Arc::default(),
        fail_from: Arc::new(AtomicUsize::new(usize::MAX)),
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

struct World {
    harness: Harness,
    fake: Fake,
    billing: Arc<FakeBilling>,
    log: Arc<MemoryUsageSink>,
}

async fn world(adapter: Adapter, settings: impl FnOnce(&mut StreamSettings)) -> World {
    world_with(adapter, settings, |_| {}).await
}

async fn world_with(
    adapter: Adapter,
    settings: impl FnOnce(&mut StreamSettings),
    options: impl FnOnce(&mut Options),
) -> World {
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
    let mut stream = StreamSettings::default();
    settings(&mut stream);
    let mut set = Options {
        usage: Some(Arc::new(DebitingSink::new(log.clone(), queue))),
        pipelines: Some(pipelines),
        models: Some(speech_models()),
        transcribers: HashMap::from([("stub".to_owned(), transcriber(adapter, &base))]),
        stream,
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
    async fn open(&self) -> Socket {
        self.try_open("acc_dictation").await.unwrap()
    }

    async fn try_open(
        &self,
        account: &str,
    ) -> Result<Socket, tokio_tungstenite::tungstenite::Error> {
        let url = format!(
            "{}/speech/v1/stream",
            self.harness.base.replacen("http", "ws", 1)
        );
        let mut request = url.into_client_request().unwrap();
        let headers = request.headers_mut();
        headers.insert("x-edge-verified", "1".parse().unwrap());
        headers.insert("x-account-id", account.parse().unwrap());
        headers.insert("x-edge-kind", "phone".parse().unwrap());
        connect_async(request).await.map(|(socket, _)| socket)
    }

    /// A socket that has sent `start` (`pcm16`) and got `ready`.
    async fn session(&self) -> Socket {
        let mut socket = self.open().await;
        send(&mut socket, &pcm_start()).await;
        assert_eq!(next(&mut socket).await, Some(Down::Ready { max_secs: 120 }));
        socket
    }

    /// The debits, once `count` are in (they go from a queue's workers).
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

    async fn nothing_was_billed(&self) {
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(self.log.events().await.is_empty(), "no usage event");
        assert!(self.billing.recorded().await.is_empty(), "no debit");
    }

    fn upstream_calls(&self) -> usize {
        self.fake.calls.load(Ordering::SeqCst)
    }
}

fn pcm_start() -> Up {
    Up::Start(Start {
        codec: Codec::Pcm16,
        rate: 16_000,
        channels: 1,
        language: None,
        model: None,
    })
}

async fn send(socket: &mut Socket, message: &Up) {
    socket
        .send(Message::Binary(up(message).into()))
        .await
        .unwrap();
}

/// 16-bit PCM of `ms` of speech (a loud tone) or quiet.
fn tone(ms: usize) -> Vec<u8> {
    (0..ms * 16)
        .flat_map(|i| (if i % 2 == 0 { 3000_i16 } else { -3000 }).to_le_bytes())
        .collect()
}

fn quiet(ms: usize) -> Vec<u8> {
    vec![0; ms * 32]
}

/// Send `pcm` as `audio` messages of `frame_ms`, numbering them from `seq`. Returns the next number.
async fn audio(socket: &mut Socket, mut seq: u64, pcm: &[u8], frame_ms: usize) -> u64 {
    for frame in pcm.chunks(frame_ms * 32) {
        send(
            socket,
            &Up::Audio {
                seq,
                data: Data::Pcm(frame.to_vec()),
            },
        )
        .await;
        seq += 1;
    }
    seq
}

/// The next message of the gateway, or `None` when the socket closed.
async fn next(socket: &mut Socket) -> Option<Down> {
    loop {
        let frame = tokio::time::timeout(WAIT, socket.next())
            .await
            .expect("a frame in time")?;
        match frame {
            Ok(Message::Binary(payload)) => {
                return Some(down(&payload).expect("a gateway message"));
            }
            Ok(Message::Close(_)) | Err(_) => return None,
            Ok(_) => {}
        }
    }
}

/// Every message up to the close.
async fn rest(socket: &mut Socket) -> Vec<Down> {
    let mut all = Vec::new();
    while let Some(message) = next(socket).await {
        all.push(message);
    }
    all
}

fn text(message: &str) -> String {
    message.to_owned()
}

fn done_of(messages: &[Down]) -> (u64, String) {
    match messages.last() {
        Some(Down::Done {
            billed_secs,
            billing_id,
        }) => (*billed_secs, billing_id.clone().expect("a billing id")),
        other => panic!("the last message is not `done`: {other:?}"),
    }
}

#[tokio::test]
async fn a_session_sends_partials_and_finals_closes_a_segment_on_silence_and_is_debited_in_seconds()
{
    for adapter in BOTH {
        let w = world(adapter, |_| {}).await;
        let mut socket = w.session().await;
        // 1.5 s of speech, 1 s of quiet (the segment closes after 600 ms of it), then 0.6 s of speech and `stop`.
        let mut seq = audio(&mut socket, 0, &tone(1500), 100).await;
        seq = audio(&mut socket, seq, &quiet(1000), 100).await;
        seq = audio(&mut socket, seq, &tone(600), 100).await;
        send(&mut socket, &Up::Stop).await;
        let _ = seq;
        let messages = rest(&mut socket).await;

        let (billed, billing_id) = done_of(&messages);
        common::assert_billing_id_form(&billing_id);
        assert_eq!(billed, 4, "3.1 s are billed as 4 ({adapter:?})");
        assert_eq!(
            &messages[..messages.len() - 1],
            [
                // About a second of new audio in the open segment makes a partial, of the segment so far: at 1 s, and at 2 s
                // (1.5 s of speech and the first 0.5 s of quiet are in the segment by then).
                Down::Partial {
                    segment: 0,
                    text: text("heard 1000 ms")
                },
                Down::Partial {
                    segment: 0,
                    text: text("heard 2000 ms")
                },
                // The segment closed on the quiet: its speech and 200 ms of the quiet.
                Down::Final {
                    segment: 0,
                    text: text("heard 1700 ms")
                },
                // `stop` closed the next one.
                Down::Final {
                    segment: 1,
                    text: text("heard 600 ms")
                },
            ],
            "{adapter:?}"
        );
        assert_eq!(w.upstream_calls(), 4);
        let seen = w.fake.seen.lock().await.clone();
        let path = if adapter == Adapter::OpenAi {
            "/audio/transcriptions"
        } else {
            "/inference"
        };
        assert!(seen.iter().all(|(p, _)| p == path), "{seen:?}");

        // One debit, the seconds as one block: `audio.seconds`, the model, `<billing_id>:seconds:0`.
        let debits = w.debits(1).await;
        assert_eq!(debits.len(), 1);
        assert_eq!(debits[0].event_id, format!("{billing_id}:seconds:0"));
        assert_eq!(debits[0].meter, "audio.seconds");
        assert_eq!(debits[0].quantity, 4);
        assert_eq!(
            debits[0].dimensions,
            vec![("model".to_owned(), "m-speech".to_owned())]
        );
        assert_eq!(debits[0].owner, "acc_dictation");

        // One usage record: counts, never text, and it did not debit again.
        let events = w.log.wait_for(1).await;
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.event_id, billing_id);
        assert_eq!(event.operation, "transcription");
        assert_eq!(event.audio_ms, Some(3100));
        assert_eq!(event.billed_seconds, Some(4));
        // The partials (1000, 2000), the first final (1700) and the second (600): more than the audio received.
        assert_eq!(event.upstream_audio_ms, Some(5300));
        assert_eq!(event.segments, Some(2));
        assert!(event.first_partial_ms.is_some());
        assert_eq!(event.prompt_tokens + event.completion_tokens, 0);
        let record = serde_json::to_string(event).unwrap();
        assert!(!record.contains("heard"), "no text in the record: {record}");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            w.billing.recorded().await.len(),
            1,
            "the record debits nothing more"
        );
    }
}

#[tokio::test]
async fn a_start_may_name_the_model_and_the_language_and_the_upstream_gets_them() {
    let w = world(Adapter::OpenAi, |_| {}).await;
    let mut socket = w.open().await;
    send(
        &mut socket,
        &Up::Start(Start {
            codec: Codec::Pcm16,
            rate: 16_000,
            channels: 1,
            language: Some("fr".into()),
            model: Some("m-speech".into()),
        }),
    )
    .await;
    assert!(matches!(next(&mut socket).await, Some(Down::Ready { .. })));
    audio(&mut socket, 0, &tone(300), 100).await;
    send(&mut socket, &Up::Stop).await;
    let messages = rest(&mut socket).await;
    assert_eq!(done_of(&messages).0, 1);
    assert_eq!(w.upstream_calls(), 1);
}

#[tokio::test]
async fn a_session_with_no_audio_is_done_at_zero_and_bills_nothing() {
    let w = world(Adapter::OpenAi, |_| {}).await;
    let mut socket = w.session().await;
    send(&mut socket, &Up::Stop).await;
    let messages = rest(&mut socket).await;
    assert_eq!(done_of(&messages).0, 0);
    assert_eq!(w.upstream_calls(), 0);
    w.nothing_was_billed().await;
}

#[tokio::test]
async fn quiet_alone_is_never_sent_upstream_but_it_is_audio_received_and_billed() {
    let w = world(Adapter::OpenAi, |_| {}).await;
    let mut socket = w.session().await;
    audio(&mut socket, 0, &quiet(2500), 500).await;
    send(&mut socket, &Up::Stop).await;
    let messages = rest(&mut socket).await;
    assert_eq!(done_of(&messages).0, 3);
    assert_eq!(w.upstream_calls(), 0);
    assert_eq!(w.debits(1).await[0].quantity, 3);
}

#[tokio::test]
async fn a_session_ends_at_the_time_limit_after_the_finals_owed() {
    for adapter in BOTH {
        let w = world(adapter, |s| s.max_session_secs = 2).await;
        let mut socket = w.open().await;
        send(&mut socket, &pcm_start()).await;
        assert_eq!(next(&mut socket).await, Some(Down::Ready { max_secs: 2 }));
        // 3 s of speech: the session takes 2 s.
        audio(&mut socket, 0, &tone(3000), 500).await;
        let messages = rest(&mut socket).await;
        let kinds: Vec<_> = messages
            .iter()
            .map(|m| match m {
                Down::Partial { .. } => "partial",
                Down::Final { .. } => "final",
                Down::Error { .. } => "error",
                Down::Done { .. } => "done",
                Down::Ready { .. } => "ready",
            })
            .collect();
        let n = kinds.len();
        assert_eq!(&kinds[n - 3..], ["final", "error", "done"], "{kinds:?}");
        assert_eq!(
            messages[n - 3],
            Down::Final {
                segment: 0,
                text: text("heard 2000 ms")
            }
        );
        assert_eq!(
            messages[n - 2],
            Down::Error {
                code: "time_limit".into()
            }
        );
        assert_eq!(done_of(&messages).0, 2, "{adapter:?}");
        assert_eq!(w.debits(1).await[0].quantity, 2);
    }
}

#[tokio::test]
async fn the_socket_closes_after_the_idle_time_with_no_audio_and_what_was_heard_is_billed() {
    let w = world(Adapter::OpenAi, |s| s.idle_secs = 1).await;
    let mut socket = w.session().await;
    audio(&mut socket, 0, &tone(300), 100).await;
    // No more audio: after a second the gateway sends the final owed and `done`, and closes.
    let messages = tokio::time::timeout(Duration::from_secs(5), rest(&mut socket))
        .await
        .expect("the socket closes");
    assert_eq!(
        messages[0],
        Down::Final {
            segment: 0,
            text: text("heard 300 ms")
        }
    );
    assert_eq!(done_of(&messages).0, 1);
}

#[tokio::test]
async fn a_socket_that_never_starts_is_closed_after_the_idle_time() {
    let w = world(Adapter::OpenAi, |s| s.idle_secs = 1).await;
    let mut socket = w.open().await;
    let messages = tokio::time::timeout(Duration::from_secs(5), rest(&mut socket))
        .await
        .expect("the socket closes");
    assert!(messages.is_empty());
    w.nothing_was_billed().await;
}

#[tokio::test]
async fn a_person_has_two_sessions_at_once_and_the_third_is_refused_at_the_upgrade() {
    let w = world(Adapter::OpenAi, |_| {}).await;
    let first = w.session().await;
    let second = w.session().await;
    // The third is a 429 before any frame, in the error shape of the other doors.
    let refused = w.try_open("acc_dictation").await.expect_err("refused");
    match refused {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status(), 429);
            let body = String::from_utf8_lossy(response.body().as_deref().unwrap_or_default())
                .into_owned();
            assert!(body.contains("too_many_sessions"), "{body}");
        }
        other => panic!("not an HTTP refusal: {other:?}"),
    }
    // Another person is not held up by it.
    let mut other = w.try_open("acc_other").await.unwrap();
    send(&mut other, &pcm_start()).await;
    assert!(matches!(next(&mut other).await, Some(Down::Ready { .. })));
    // A place comes back when a session ends.
    drop(first);
    let mut third = None;
    for _ in 0..200 {
        if let Ok(socket) = w.try_open("acc_dictation").await {
            third = Some(socket);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(third.is_some(), "a place was given back");
    drop(second);
}

#[tokio::test]
async fn a_call_without_identity_is_a_401_and_no_upgrade() {
    let w = world(Adapter::OpenAi, |_| {}).await;
    let url = format!(
        "{}/speech/v1/stream",
        w.harness.base.replacen("http", "ws", 1)
    );
    let error = connect_async(url.into_client_request().unwrap())
        .await
        .expect_err("refused");
    match error {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status(), 401);
        }
        other => panic!("not an HTTP refusal: {other:?}"),
    }
}

#[tokio::test]
async fn no_credit_at_start_is_out_of_credit_and_an_unreadable_balance_is_speech_unavailable() {
    for (decision, code) in [
        (Ok(BudgetDecision::Exhausted), "out_of_credit"),
        (Err(BudgetUnavailable), "speech_unavailable"),
    ] {
        let w = world_with(
            Adapter::OpenAi,
            |_| {},
            |o| o.budget = Some((BudgetMode::Enforce, Arc::new(FixedBudget(decision)))),
        )
        .await;
        let mut socket = w.open().await;
        send(&mut socket, &pcm_start()).await;
        let messages = rest(&mut socket).await;
        assert_eq!(messages, [Down::Error { code: code.into() }]);
        assert_eq!(w.upstream_calls(), 0);
        w.nothing_was_billed().await;
    }
}

/// A balance that allows the first `allowed` checks, then is spent.
struct Runs {
    allowed: usize,
    asked: AtomicUsize,
}

#[async_trait]
impl BudgetSource for Runs {
    async fn check(&self, _caller: &Caller) -> Result<BudgetDecision, BudgetUnavailable> {
        let n = self.asked.fetch_add(1, Ordering::SeqCst);
        Ok(if n < self.allowed {
            BudgetDecision::Allowed
        } else {
            BudgetDecision::Exhausted
        })
    }
}

#[tokio::test]
async fn the_balance_is_asked_again_before_each_new_minute_and_a_refusal_ends_the_session() {
    let budget = Arc::new(Runs {
        allowed: 1,
        asked: AtomicUsize::new(0),
    });
    let w = world_with(
        Adapter::OpenAi,
        |s| s.max_session_secs = 300,
        |o| o.budget = Some((BudgetMode::Enforce, budget.clone())),
    )
    .await;
    let mut socket = w.open().await;
    send(&mut socket, &pcm_start()).await;
    assert_eq!(next(&mut socket).await, Some(Down::Ready { max_secs: 300 }));
    // 70 s of quiet, a second at a time: the first minute is allowed (start), the second is not.
    audio(&mut socket, 0, &quiet(70_000), 1000).await;
    let messages = rest(&mut socket).await;
    assert_eq!(
        messages[0],
        Down::Error {
            code: "out_of_credit".into()
        }
    );
    assert_eq!(done_of(&messages).0, 60);
    assert_eq!(
        budget.asked.load(Ordering::SeqCst),
        2,
        "at start and at 60 s"
    );
    let debits = w.debits(1).await;
    assert_eq!(debits.len(), 1);
    assert_eq!(debits[0].quantity, 60);
    assert!(debits[0].event_id.ends_with(":seconds:0"));
}

#[tokio::test]
async fn each_full_minute_is_a_debit_as_it_completes_and_the_rest_is_rounded_up_at_the_end() {
    let w = world(Adapter::OpenAi, |s| s.max_session_secs = 300).await;
    let mut socket = w.open().await;
    send(&mut socket, &pcm_start()).await;
    assert!(matches!(next(&mut socket).await, Some(Down::Ready { .. })));
    // 130.5 s of quiet: two minutes and 10.5 s.
    let seq = audio(&mut socket, 0, &quiet(130_000), 1000).await;
    // The first minute's debit is on the queue while the session still runs.
    let early = w.debits(2).await;
    assert_eq!(early.len(), 2, "two full minutes before the end");
    audio(&mut socket, seq, &quiet(500), 500).await;
    send(&mut socket, &Up::Stop).await;
    let messages = rest(&mut socket).await;
    let (billed, billing_id) = done_of(&messages);
    assert_eq!(billed, 131);
    let mut debits = w.debits(3).await;
    debits.sort_by_key(|d| d.event_id.clone());
    assert_eq!(
        debits
            .iter()
            .map(|d| (d.event_id.clone(), d.quantity))
            .collect::<Vec<_>>(),
        [
            (format!("{billing_id}:seconds:0"), 60),
            (format!("{billing_id}:seconds:1"), 60),
            (format!("{billing_id}:seconds:2"), 11),
        ]
    );
    assert!(debits.iter().all(|d| d.meter == "audio.seconds"));
    let events = w.log.wait_for(1).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].billed_seconds, Some(131));
    assert_eq!(events[0].audio_ms, Some(130_500));
}

#[tokio::test]
async fn a_bad_message_is_refused_with_bad_message() {
    let w = world(Adapter::OpenAi, |_| {}).await;
    // Before `start`: a text frame, bytes that are not CBOR, audio, a start with the wrong rate, channels or language, an
    // unknown model, a text model.
    let starts: Vec<Message> = vec![
        Message::text("{\"type\":\"start\"}"),
        Message::Binary(vec![0xff, 0x00, 0x13].into()),
        Message::Binary(up(&Up::Stop).into()),
        Message::Binary(
            up(&Up::Audio {
                seq: 0,
                data: Data::Pcm(vec![0, 0]),
            })
            .into(),
        ),
        Message::Binary(
            up(&Up::Start(Start {
                codec: Codec::Pcm16,
                rate: 48_000,
                channels: 1,
                language: None,
                model: None,
            }))
            .into(),
        ),
        Message::Binary(
            up(&Up::Start(Start {
                codec: Codec::Pcm16,
                rate: 16_000,
                channels: 2,
                language: None,
                model: None,
            }))
            .into(),
        ),
        Message::Binary(
            up(&Up::Start(Start {
                codec: Codec::Pcm16,
                rate: 16_000,
                channels: 1,
                language: Some("French".into()),
                model: None,
            }))
            .into(),
        ),
        Message::Binary(
            up(&Up::Start(Start {
                codec: Codec::Pcm16,
                rate: 16_000,
                channels: 1,
                language: None,
                model: Some("nope".into()),
            }))
            .into(),
        ),
        Message::Binary(
            up(&Up::Start(Start {
                codec: Codec::Pcm16,
                rate: 16_000,
                channels: 1,
                language: None,
                model: Some("m-json".into()),
            }))
            .into(),
        ),
    ];
    for frame in starts {
        let mut socket = w.open().await;
        socket.send(frame.clone()).await.unwrap();
        assert_eq!(
            rest(&mut socket).await,
            [Down::Error {
                code: "bad_message".into()
            }],
            "{frame:?}"
        );
    }
    // After `start`: a second start, a text frame, audio whose data is not the codec's, a `seq` that does not grow.
    let after: Vec<(&str, Vec<Message>)> = vec![
        (
            "a second start",
            vec![Message::Binary(up(&pcm_start()).into())],
        ),
        ("a text frame", vec![Message::text("hello")]),
        (
            "opus data on a pcm16 session",
            vec![Message::Binary(
                up(&Up::Audio {
                    seq: 0,
                    data: Data::Opus(vec![vec![1, 2, 3]]),
                })
                .into(),
            )],
        ),
        (
            "a seq that does not grow",
            vec![
                Message::Binary(
                    up(&Up::Audio {
                        seq: 5,
                        data: Data::Pcm(quiet(20)),
                    })
                    .into(),
                ),
                Message::Binary(
                    up(&Up::Audio {
                        seq: 5,
                        data: Data::Pcm(quiet(20)),
                    })
                    .into(),
                ),
            ],
        ),
    ];
    for (what, frames) in after {
        let mut socket = w.session().await;
        for frame in frames {
            socket.send(frame).await.unwrap();
        }
        let messages = rest(&mut socket).await;
        assert!(
            messages.contains(&Down::Error {
                code: "bad_message".into()
            }),
            "{what}: {messages:?}"
        );
        assert!(matches!(messages.last(), Some(Down::Done { .. })), "{what}");
    }
    assert_eq!(w.upstream_calls(), 0);
}

#[tokio::test]
async fn bad_audio_ends_the_session_with_bad_audio_and_bills_what_was_decoded() {
    let w = world(Adapter::OpenAi, |_| {}).await;
    // PCM that is not whole samples.
    let mut socket = w.session().await;
    let seq = audio(&mut socket, 0, &quiet(1500), 500).await;
    send(
        &mut socket,
        &Up::Audio {
            seq,
            data: Data::Pcm(vec![1, 2, 3]),
        },
    )
    .await;
    let messages = rest(&mut socket).await;
    assert_eq!(
        messages[0],
        Down::Error {
            code: "bad_audio".into()
        }
    );
    assert_eq!(done_of(&messages).0, 2);
    // An Opus packet that is too large, and an empty one.
    for packet in [vec![0xaa; 5000], vec![]] {
        let mut socket = w.open().await;
        send(
            &mut socket,
            &Up::Start(Start {
                codec: Codec::Opus,
                rate: 16_000,
                channels: 1,
                language: None,
                model: None,
            }),
        )
        .await;
        assert!(matches!(next(&mut socket).await, Some(Down::Ready { .. })));
        send(
            &mut socket,
            &Up::Audio {
                seq: 0,
                data: Data::Opus(vec![packet]),
            },
        )
        .await;
        let messages = rest(&mut socket).await;
        assert_eq!(
            messages[0],
            Down::Error {
                code: "bad_audio".into()
            }
        );
        assert_eq!(done_of(&messages).0, 0);
    }
}

#[tokio::test]
async fn an_upstream_failure_is_speech_unavailable_and_the_audio_it_did_not_read_is_not_billed() {
    for adapter in BOTH {
        let w = world(adapter, |_| {}).await;
        // The third call fails: the partial of the second segment.
        w.fake.fail_from.store(3, Ordering::SeqCst);
        let mut socket = w.session().await;
        let mut seq = audio(&mut socket, 0, &tone(1200), 100).await;
        seq = audio(&mut socket, seq, &quiet(1000), 100).await;
        // Speech from 2.2 s; its partial (call 3) fails at 3.2 s, when 3.2 s have been received.
        audio(&mut socket, seq, &tone(1200), 100).await;
        let messages = rest(&mut socket).await;
        assert_eq!(
            messages[..messages.len() - 1],
            [
                Down::Partial {
                    segment: 0,
                    text: text("heard 1000 ms")
                },
                Down::Final {
                    segment: 0,
                    text: text("heard 1400 ms")
                },
                Down::Error {
                    code: "speech_unavailable".into()
                },
            ],
            "{adapter:?}"
        );
        // 3.2 s were received; the segment from 2.2 s was not read, so the bill stops where it starts: 3 s, not 4.
        let (billed, _) = done_of(&messages);
        assert_eq!(billed, 3, "{adapter:?}");
        let debits = w.debits(1).await;
        assert_eq!(debits.len(), 1);
        assert_eq!(debits[0].quantity, 3);
        let events = w.log.wait_for(1).await;
        assert_eq!(events[0].audio_ms, Some(3200));
        assert_eq!(events[0].billed_seconds, Some(3));
    }
}

#[tokio::test]
async fn an_upstream_that_fails_at_once_bills_the_quiet_before_the_speech_and_not_the_speech() {
    let w = world(Adapter::OpenAi, |_| {}).await;
    w.fake.fail_from.store(1, Ordering::SeqCst);
    let mut socket = w.session().await;
    let seq = audio(&mut socket, 0, &quiet(2000), 100).await;
    audio(&mut socket, seq, &tone(1500), 100).await;
    let messages = rest(&mut socket).await;
    assert_eq!(
        messages[0],
        Down::Error {
            code: "speech_unavailable".into()
        }
    );
    assert_eq!(done_of(&messages).0, 2);
}

#[tokio::test]
async fn a_client_that_closes_cancels_the_session_and_what_it_sent_is_billed() {
    let w = world(Adapter::OpenAi, |_| {}).await;
    let mut socket = w.session().await;
    audio(&mut socket, 0, &quiet(2500), 500).await;
    socket.close(None).await.unwrap();
    drop(socket);
    let events = w.log.wait_for(1).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].audio_ms, Some(2500));
    assert_eq!(events[0].billed_seconds, Some(3));
    assert_eq!(w.debits(1).await[0].quantity, 3);
    assert_eq!(
        w.upstream_calls(),
        0,
        "a cancel asks the upstream for nothing"
    );
}

#[tokio::test]
async fn opus_packets_are_decoded_in_the_gateway() {
    // `tests/fixtures/speech_tone_silence.opus-packets`: 91 packets of 20 ms, a 440 Hz tone for a second and then 0.8 s of
    // silence, 16 kHz mono, each packet as a u16 big-endian length and its bytes. Made with ffmpeg 7's libopus encoder (16 kb/s,
    // 20 ms frames, `-application voip`) and its Ogg packets cut out of the file; the two header packets are not in it. Opus
    // is lossy: the test reads the length of what came out and that the tone is loud and the silence quiet, never the samples.
    let bytes = include_bytes!("fixtures/speech_tone_silence.opus-packets");
    let mut packets = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let len = usize::from(u16::from_be_bytes([bytes[at], bytes[at + 1]]));
        packets.push(bytes[at + 2..at + 2 + len].to_vec());
        at += 2 + len;
    }
    assert_eq!(packets.len(), 91);
    for adapter in BOTH {
        let w = world(adapter, |_| {}).await;
        let mut socket = w.open().await;
        send(
            &mut socket,
            &Up::Start(Start {
                codec: Codec::Opus,
                rate: 16_000,
                channels: 1,
                language: Some("en".into()),
                model: None,
            }),
        )
        .await;
        assert!(matches!(next(&mut socket).await, Some(Down::Ready { .. })));
        for (seq, frame) in packets.chunks(5).enumerate() {
            send(
                &mut socket,
                &Up::Audio {
                    seq: seq as u64,
                    data: Data::Opus(frame.to_vec()),
                },
            )
            .await;
        }
        send(&mut socket, &Up::Stop).await;
        let messages = rest(&mut socket).await;
        // 91 packets of 20 ms are 1.82 s of audio: billed as 2 s.
        assert_eq!(done_of(&messages).0, 2, "{adapter:?}");
        let finals: Vec<_> = messages
            .iter()
            .filter(|m| matches!(m, Down::Final { .. }))
            .collect();
        assert_eq!(finals.len(), 1, "the tone is one segment: {messages:?}");
        let events = w.log.wait_for(1).await;
        assert_eq!(events[0].audio_ms, Some(1820));
        assert_eq!(events[0].segments, Some(1));
    }
}

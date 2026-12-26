//! The live dictation session: `GET {speech}/stream`, a WebSocket upgrade on the `speech` surface (default `/speech/v1`).
//!
//! * **Who.** The caller is read from the edge's stamp **before** the upgrade, as the Responses WebSocket mode reads it
//!   ([`crate::responses_ws`]): no identity is a plain 401 and no upgrade. An edge in front checks a signed ticket and each
//!   signed message, and forwards each payload as one binary frame; the gateway checks no signature and trusts the stamp.
//! * **Messages.** One CBOR map with integer keys per binary frame ([`crate::speech_wire`]; the table is in `docs/speech.md`).
//!   The client sends `start`, then `audio` messages, then `stop`. The gateway answers `ready`, then `partial` and `final` for
//!   each segment, `error` when the session cannot go on, and `done` with the seconds billed. A client cancels by closing.
//! * **Audio.** Opus packets are decoded to 16 kHz mono PCM here ([`crate::speech_opus`]); `pcm16` is taken as it is. The
//!   PCM goes to the segmenter ([`crate::speech_segment`]), which holds one open segment. About once a second of new audio, the
//!   open segment goes upstream again for a `partial`; when it closes (600 ms of quiet, or 15 s) it goes once more for its
//!   `final`. Each call is the first slice's [`crate::transcribe::Transcriber`], with the PCM as a WAV file.
//! * **Limits** (`speech.stream`). A session ends after `maxSessionSeconds` of audio (`error time_limit`, after the finals owed),
//!   and the socket closes after `idleSeconds` with no audio. A person has `maxSessions` at once on a replica; one more is
//!   refused 429 at the upgrade.
//! * **Billing.** The balance is asked at `start` (no credit is `error out_of_credit`, no answer `error speech_unavailable`)
//!   and again before each new minute of audio. The seconds billed are the decoded samples received, never the wall clock and
//!   never the audio sent upstream again for partials. Each full minute is one `audio.seconds` debit as it completes, and the
//!   rest goes at the end, rounded up ([`crate::debit::audio_blocks`]). The usage record comes at the end.
//! * **When the upstream fails** the session ends with `error speech_unavailable`: the audio of the segment it could not read
//!   is not billed (only what was transcribed, or came before the segment, is), beyond the minutes already debited.
//! * **Nothing is kept.** The audio is in memory for the open segment; the text is sent and dropped. Neither is written to disk
//!   or to a log, and the logs carry counts only.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Extension;
use axum::extract::State;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use serde_json::json;
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::api::{Gateway, spawn_record};
use crate::catalogue::{ModelEntry, ModelKind};
use crate::debit::{AUDIO_BLOCK_SECONDS, AudioBlock};
use crate::error::GatewayError;
use crate::identity::Caller;
use crate::signed_agents::SignedCall;
use crate::speech_opus::OpusPcm;
use crate::speech_segment::{Closed, SegmentSettings, Segmenter, WINDOW_SAMPLES};
use crate::speech_wire::{self as wire, Code, Codec, Data, Up};
use crate::telemetry::{InferenceTarget, Outcome};
use crate::tokens::ResponseMeta;
use crate::transcribe::{Audio, TranscribeError, TranscribeRequest, Transcriber};
use crate::transcriptions::AudioRefusal;
use crate::usage::UsageEvent;
use crate::wire::Wire;

/// Samples in a second of the session's audio.
const RATE: u64 = 16_000;
/// Samples in a debit block (a minute).
const BLOCK_SAMPLES: u64 = AUDIO_BLOCK_SECONDS * RATE;

/// `speech.stream`, resolved. The defaults are the file's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamSettings {
    /// The longest session, in seconds of audio.
    pub max_session_secs: u64,
    /// The socket closes after this many seconds with no audio.
    pub idle_secs: u64,
    /// Sessions one person may have open at once on a replica.
    pub max_sessions: usize,
    /// Quiet that closes a segment, in milliseconds.
    pub silence_ms: u64,
    /// The longest segment, in milliseconds.
    pub max_segment_ms: u64,
    /// Audio that makes a partial due, in milliseconds.
    pub partial_interval_ms: u64,
    /// A window of audio under this RMS (16-bit scale) is quiet.
    pub silence_rms: u32,
    /// The largest frame, in bytes.
    pub max_frame_bytes: usize,
    /// The model of a `start` that names none. Without it, the catalogue's only transcription model.
    pub default_model: Option<String>,
}

impl Default for StreamSettings {
    fn default() -> Self {
        Self {
            max_session_secs: 120,
            idle_secs: 30,
            max_sessions: 2,
            silence_ms: 600,
            max_segment_ms: 15_000,
            partial_interval_ms: 1000,
            silence_rms: 400,
            max_frame_bytes: 64 << 10,
            default_model: None,
        }
    }
}

impl StreamSettings {
    fn segments(&self) -> SegmentSettings {
        SegmentSettings {
            silence_ms: self.silence_ms,
            max_segment_ms: self.max_segment_ms,
            partial_interval_ms: self.partial_interval_ms,
            silence_rms: self.silence_rms,
        }
    }
}

/// The settings and the count of open sessions of each person on this replica.
pub struct Stream {
    /// The settings.
    pub settings: StreamSettings,
    open: Mutex<HashMap<String, Arc<AtomicUsize>>>,
}

impl Default for Stream {
    fn default() -> Self {
        Self::new(StreamSettings::default())
    }
}

/// A person's place among their open sessions; dropping it gives it back.
pub struct SessionSlot(Arc<AtomicUsize>);

impl Drop for SessionSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Stream {
    /// A counter with these settings.
    #[must_use]
    pub fn new(settings: StreamSettings) -> Self {
        Self {
            settings,
            open: Mutex::default(),
        }
    }

    /// Take a place for `account`, or `None` when it has `max_sessions`. The count is this replica's.
    pub async fn acquire(&self, account: &str) -> Option<SessionSlot> {
        let mut open = self.open.lock().await;
        // A person with no open session needs no entry.
        open.retain(|_, count| Arc::strong_count(count) > 1 || count.load(Ordering::SeqCst) > 0);
        let count = open.entry(account.to_owned()).or_default();
        if count.load(Ordering::SeqCst) >= self.settings.max_sessions {
            return None;
        }
        count.fetch_add(1, Ordering::SeqCst);
        Some(SessionSlot(Arc::clone(count)))
    }
}

/// The handler of `GET {speech}/stream`. The caller is read from the upgrade request before the upgrade.
pub(crate) async fn upgrade(
    State(gateway): State<Arc<Gateway>>,
    signed: Option<Extension<SignedCall>>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let caller = match signed {
        Some(Extension(SignedCall(outcome))) => outcome.map_err(GatewayError::Signed),
        None => gateway
            .identity
            .caller(&headers)
            .await
            .map_err(|_| GatewayError::MissingIdentity),
    };
    let caller = match caller {
        Ok(caller) => caller,
        Err(error) => return error.into_response(),
    };
    // The orchestrator is asked once for each request, and a socket stays open for hours: a person who left the project would go
    // on at its owner's cost. A project call is a request of its own.
    if caller.project.is_some() {
        return GatewayError::Signed(crate::signed_agents::SignedRefusal::ProjectRefused)
            .into_response();
    }
    let upgrade = match upgrade {
        Ok(upgrade) => upgrade,
        Err(rejection) => return rejection.into_response(),
    };
    let Some(slot) = gateway.stream.acquire(&caller.account_id).await else {
        return GatewayError::Audio(AudioRefusal {
            status: 429,
            code: "too_many_sessions",
            param: "",
            message: format!(
                "You already have {} dictation sessions open, the most one account may have at once. Close one and retry.",
                gateway.stream.settings.max_sessions
            ),
        })
        .into_response();
    };
    let max = gateway.stream.settings.max_frame_bytes;
    upgrade
        .max_message_size(max)
        .max_frame_size(max)
        .on_upgrade(move |socket| serve(socket, gateway, caller, headers, slot))
}

/// Why a session stopped taking audio.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Halt {
    /// The client sent `stop`.
    Stop,
    /// The client closed the socket, or the connection dropped.
    Cancel,
    /// No audio for `idleSeconds`.
    Idle,
    /// A reason the client is told, after the finals owed.
    Code(Code),
    /// The upstream did not give a transcript.
    Upstream,
}

impl Halt {
    /// A fixed word for the log.
    fn word(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Cancel => "cancel",
            Self::Idle => "idle",
            Self::Code(code) => code.as_str(),
            Self::Upstream => "speech_unavailable",
        }
    }

    /// The status the call's span ends with.
    fn status(self) -> u16 {
        match self {
            Self::Stop | Self::Cancel | Self::Idle | Self::Code(Code::TimeLimit) => 200,
            Self::Code(Code::OutOfCredit) => 402,
            Self::Code(Code::BadAudio | Code::BadMessage) => 400,
            Self::Code(Code::SpeechUnavailable) | Self::Upstream => 503,
        }
    }
}

fn valid_language(language: &str) -> bool {
    (2..=3).contains(&language.len()) && language.bytes().all(|b| b.is_ascii_lowercase())
}

fn ms_of(samples: u64) -> u64 {
    samples / (RATE / 1000)
}

struct Session {
    socket: WebSocket,
    gateway: Arc<Gateway>,
    caller: Caller,
    entry: Arc<ModelEntry>,
    transcriber: Arc<dyn Transcriber>,
    forwarded: Vec<(HeaderName, HeaderValue)>,
    language: Option<String>,
    codec: Codec,
    opus: Option<OpusPcm>,
    segmenter: Segmenter,
    started: Instant,
    event_id: String,
    occurred_at: chrono::DateTime<chrono::Utc>,
    max_samples: u64,
    /// The samples decoded so far: what is billed.
    decoded: u64,
    /// The minutes the balance was asked for, the first at `start`.
    admitted_minutes: u64,
    /// The blocks already put on the debit queue: the full minutes, then the rest.
    blocks_debited: u64,
    /// The seconds of those blocks: what `done` says and the record's `billed_seconds`.
    billed_secs: u64,
    /// The number of the open segment, and so how many have closed.
    segments: u64,
    /// The last `seq` read.
    last_seq: Option<u64>,
    /// Milliseconds of audio sent upstream, resends included.
    upstream_ms: u64,
    first_partial_ms: Option<u64>,
    /// Up to here, in milliseconds, the audio was read by the upstream or is quiet that was passed over.
    settled_ms: u64,
    /// Where the segment the upstream could not read starts, in milliseconds.
    failed_from_ms: Option<u64>,
    gone: bool,
}

/// One socket, from the upgrade to the close.
async fn serve(
    socket: WebSocket,
    gateway: Arc<Gateway>,
    caller: Caller,
    headers: HeaderMap,
    slot: SessionSlot,
) {
    let mut obs = gateway.telemetry.begin(&headers, Wire::Transcriptions);
    let mut socket = socket;
    let settings = gateway.stream.settings.clone();
    let idle = Duration::from_secs(settings.idle_secs);

    // The first message is `start`, in time.
    let start = tokio::time::timeout(idle, first_start(&mut socket)).await;
    let start = match start {
        Ok(Ok(start)) => start,
        Ok(Err(code)) => {
            refuse(&mut socket, code).await;
            finish_span(&mut obs, Halt::Code(code));
            drop(slot);
            return;
        }
        Err(_) => {
            close(&mut socket, "idle").await;
            finish_span(&mut obs, Halt::Idle);
            drop(slot);
            return;
        }
    };
    let Some(start) = start else {
        // The client left before it started.
        finish_span(&mut obs, Halt::Cancel);
        drop(slot);
        return;
    };

    let setup = match setup(&gateway, &caller, &start).await {
        Ok(setup) => setup,
        Err(code) => {
            refuse(&mut socket, code).await;
            finish_span(&mut obs, Halt::Code(code));
            drop(slot);
            return;
        }
    };
    // The balance, before the first byte of audio is read (no answer is no session: fail closed).
    if let Err(error) = gateway.budget.admit(&caller).await {
        let code = match error {
            GatewayError::BudgetExhausted => Code::OutOfCredit,
            _ => Code::SpeechUnavailable,
        };
        refuse(&mut socket, code).await;
        finish_span(&mut obs, Halt::Code(code));
        drop(slot);
        return;
    }
    let forwarded = obs.inference(
        &InferenceTarget {
            provider: setup.transcriber.target(),
            entry: &setup.entry,
        },
        &json!({"model": setup.entry.provider_model}),
    );
    let opus = match start.codec {
        Codec::Opus => match OpusPcm::new() {
            Ok(decoder) => Some(decoder),
            Err(_) => {
                refuse(&mut socket, Code::SpeechUnavailable).await;
                finish_span(&mut obs, Halt::Code(Code::SpeechUnavailable));
                drop(slot);
                return;
            }
        },
        Codec::Pcm16 => None,
    };
    let mut session = Session {
        socket,
        segmenter: Segmenter::new(settings.segments()),
        max_samples: settings.max_session_secs * RATE,
        gateway: Arc::clone(&gateway),
        caller,
        entry: setup.entry,
        transcriber: setup.transcriber,
        forwarded,
        language: start.language,
        codec: start.codec,
        opus,
        started: Instant::now(),
        event_id: crate::billing_id::new_billing_id(),
        occurred_at: chrono::Utc::now(),
        decoded: 0,
        admitted_minutes: 1,
        blocks_debited: 0,
        billed_secs: 0,
        segments: 0,
        last_seq: None,
        upstream_ms: 0,
        first_partial_ms: None,
        settled_ms: 0,
        failed_from_ms: None,
        gone: false,
    };
    session.send(wire::ready(settings.max_session_secs)).await;
    let halt = session.run(&settings).await;
    let status = halt.status();
    session.finish(halt, &mut obs).await;
    std::mem::take(&mut obs).finish(&Outcome {
        status,
        error_type: (status >= 400).then(|| halt.word().to_owned()),
        meta: ResponseMeta::default(),
    });
    drop(slot);
}

fn finish_span(obs: &mut crate::telemetry::CallObs, halt: Halt) {
    std::mem::take(obs).finish(&Outcome {
        status: halt.status(),
        error_type: (halt.status() >= 400).then(|| halt.word().to_owned()),
        meta: ResponseMeta::default(),
    });
}

/// What `start` resolved to.
struct Setup {
    entry: Arc<ModelEntry>,
    transcriber: Arc<dyn Transcriber>,
}

/// Check `start` and choose the model.
async fn setup(gateway: &Gateway, caller: &Caller, start: &wire::Start) -> Result<Setup, Code> {
    if start.rate != RATE || start.channels != 1 {
        return Err(Code::BadMessage);
    }
    if start
        .language
        .as_deref()
        .is_some_and(|l| !valid_language(l))
    {
        return Err(Code::BadMessage);
    }
    let speech = |entry: &Arc<ModelEntry>| entry.extras.kind == ModelKind::Transcription;
    let entry = match start.model.as_deref() {
        Some(id) => gateway
            .catalogue
            .model(Some(caller), id)
            .await
            .filter(speech)
            .ok_or(Code::BadMessage)?,
        None => match &gateway.stream.settings.default_model {
            Some(id) => gateway
                .catalogue
                .model(Some(caller), id)
                .await
                .filter(speech)
                .ok_or(Code::SpeechUnavailable)?,
            None => {
                let mut speech_models = gateway.catalogue.models(Some(caller)).await;
                speech_models.retain(speech);
                match (speech_models.pop(), speech_models.is_empty()) {
                    (Some(only), true) => only,
                    _ => return Err(Code::SpeechUnavailable),
                }
            }
        },
    };
    let transcriber =
        gateway
            .transcribers
            .get(&entry.provider)
            .cloned()
            .ok_or(match start.model {
                Some(_) => Code::BadMessage,
                None => Code::SpeechUnavailable,
            })?;
    Ok(Setup { entry, transcriber })
}

/// The first frame, which must be `start`. `Ok(None)` when the client left; the code to refuse with otherwise.
async fn first_start(socket: &mut WebSocket) -> Result<Option<wire::Start>, Code> {
    loop {
        match socket.recv().await {
            None | Some(Err(_) | Ok(Message::Close(_))) => return Ok(None),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(Message::Binary(payload))) => {
                return match wire::parse(&payload) {
                    Ok(Up::Start(start)) => Ok(Some(start)),
                    _ => Err(Code::BadMessage),
                };
            }
            Some(Ok(Message::Text(_))) => return Err(Code::BadMessage),
        }
    }
}

/// An `error` before the session began, and the close.
async fn refuse(socket: &mut WebSocket, code: Code) {
    let _ = socket.send(Message::Binary(wire::error(code).into())).await;
    close(socket, code.as_str()).await;
}

/// How long a closing socket waits for the client's side of the close.
const CLOSE_WAIT: Duration = Duration::from_secs(2);

/// The close, as the protocol has it: our close frame, then the client's frames are read and dropped until its own close, so a
/// client that is still sending audio does not turn our last messages into a reset (a socket closed with unread data resets,
/// and the reset can discard what the client has not yet read).
async fn close(socket: &mut WebSocket, reason: &'static str) {
    let sent = socket
        .send(Message::Close(Some(CloseFrame {
            code: 1000,
            reason: reason.into(),
        })))
        .await;
    if sent.is_err() {
        return;
    }
    let _ = tokio::time::timeout(CLOSE_WAIT, async {
        while let Some(Ok(frame)) = socket.recv().await {
            if matches!(frame, Message::Close(_)) {
                break;
            }
        }
    })
    .await;
}

impl Session {
    async fn send(&mut self, payload: Vec<u8>) {
        if !self.gone
            && self
                .socket
                .send(Message::Binary(payload.into()))
                .await
                .is_err()
        {
            self.gone = true;
        }
    }

    /// Read frames until the session stops taking audio.
    async fn run(&mut self, settings: &StreamSettings) -> Halt {
        let idle = Duration::from_secs(settings.idle_secs);
        // The wall clock is a second bound: a client that trickles audio does not keep a place for ever.
        let wall = self.started + Duration::from_secs(settings.max_session_secs.saturating_mul(2));
        let mut last_audio = Instant::now();
        loop {
            let frame = tokio::select! {
                frame = self.socket.recv() => frame,
                () = tokio::time::sleep_until(last_audio + idle) => return Halt::Idle,
                () = tokio::time::sleep_until(wall) => return Halt::Code(Code::TimeLimit),
            };
            let payload = match frame {
                None | Some(Ok(Message::Close(_))) => return Halt::Cancel,
                Some(Err(error)) => {
                    // The transport refuses a frame over the limit before the gateway sees it.
                    return if error.to_string().contains("too long") {
                        Halt::Code(Code::BadMessage)
                    } else {
                        Halt::Cancel
                    };
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(Message::Text(_))) => return Halt::Code(Code::BadMessage),
                Some(Ok(Message::Binary(payload))) => payload,
            };
            match wire::parse(&payload) {
                Ok(Up::Stop) => return Halt::Stop,
                Ok(Up::Start(_)) | Err(_) => return Halt::Code(Code::BadMessage),
                Ok(Up::Audio { seq, data }) => {
                    last_audio = Instant::now();
                    if let Err(halt) = self.audio(seq, data).await {
                        return halt;
                    }
                }
            }
        }
    }

    /// One `audio` message.
    async fn audio(&mut self, seq: u64, data: Data) -> Result<(), Halt> {
        if self.last_seq.is_some_and(|last| seq <= last) {
            return Err(Halt::Code(Code::BadMessage));
        }
        self.last_seq = Some(seq);
        match (self.codec, data) {
            (Codec::Opus, Data::Opus(packets)) => {
                for packet in packets {
                    let Some(decoder) = self.opus.as_mut() else {
                        return Err(Halt::Code(Code::BadAudio));
                    };
                    let samples = decoder
                        .decode(&packet)
                        .map_err(|_| Halt::Code(Code::BadAudio))?
                        .to_vec();
                    self.ingest(&samples).await?;
                }
            }
            (Codec::Pcm16, Data::Pcm(bytes)) => {
                if bytes.len() % 2 != 0 {
                    return Err(Halt::Code(Code::BadAudio));
                }
                let samples: Vec<i16> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| i16::from_le_bytes(*pair))
                    .collect();
                self.ingest(&samples).await?;
            }
            // The data does not fit the codec `start` named.
            _ => return Err(Halt::Code(Code::BadMessage)),
        }
        self.maybe_partial().await
    }

    /// Take decoded samples into the session, a window at a time, so a limit or a minute falls where it should.
    async fn ingest(&mut self, samples: &[i16]) -> Result<(), Halt> {
        for piece in samples.chunks(WINDOW_SAMPLES) {
            if self.decoded >= self.max_samples {
                return Err(Halt::Code(Code::TimeLimit));
            }
            if self.decoded >= self.admitted_minutes * BLOCK_SAMPLES {
                self.admit_next_minute().await?;
            }
            let room = usize::try_from(self.max_samples - self.decoded).unwrap_or(usize::MAX);
            let cut = piece.len().min(room);
            self.decoded += u64::try_from(cut).unwrap_or(0);
            for closed in self.segmenter.push(&piece[..cut]) {
                self.finish_segment(closed).await?;
            }
            while self.decoded >= (self.blocks_debited + 1) * BLOCK_SAMPLES {
                self.debit_block(AUDIO_BLOCK_SECONDS);
            }
            if cut < piece.len() {
                return Err(Halt::Code(Code::TimeLimit));
            }
        }
        Ok(())
    }

    /// Ask the balance before a new minute of audio.
    async fn admit_next_minute(&mut self) -> Result<(), Halt> {
        match self.gateway.budget.admit(&self.caller).await {
            Ok(()) => {
                self.admitted_minutes += 1;
                Ok(())
            }
            Err(GatewayError::BudgetExhausted) => Err(Halt::Code(Code::OutOfCredit)),
            Err(_) => Err(Halt::Code(Code::SpeechUnavailable)),
        }
    }

    /// The upstream's text for `pcm`, or `None` when it did not give one (logged as the text doors log a refusal).
    async fn transcribe(&mut self, pcm: &[i16]) -> Option<String> {
        let mut bytes = Vec::with_capacity(pcm.len() * 2);
        for sample in pcm {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        self.upstream_ms += ms_of(u64::try_from(pcm.len()).unwrap_or(0));
        let request = TranscribeRequest {
            audio: Audio::Pcm16kMono(Bytes::from(bytes)),
            model: self.entry.provider_model.clone(),
            language: self.language.clone(),
            segments: false,
            headers: self.forwarded.clone(),
        };
        match self.transcriber.transcribe(request).await {
            Ok(transcript) => Some(transcript.text),
            Err(TranscribeError::Provider(_)) => None,
            Err(TranscribeError::Refused { status, body }) => {
                if let Some(verdict) = crate::upstream_failure::judge(status, &body) {
                    crate::upstream_failure::log(self.transcriber.id(), status, &verdict, &body);
                }
                None
            }
        }
    }

    /// The `final` of a segment that closed.
    async fn finish_segment(&mut self, closed: Closed) -> Result<(), Halt> {
        let Some(text) = self.transcribe(&closed.pcm).await else {
            self.failed_from_ms = Some(closed.start_ms);
            return Err(Halt::Upstream);
        };
        let end = closed.start_ms + Segmenter::len_ms(&closed.pcm);
        self.settled_ms = self.settled_ms.max(end);
        let payload = wire::final_(self.segments, &text);
        self.segments += 1;
        self.send(payload).await;
        Ok(())
    }

    /// A `partial` of the open segment, when about a second of audio has joined it.
    async fn maybe_partial(&mut self) -> Result<(), Halt> {
        if !self.segmenter.partial_due() {
            return Ok(());
        }
        let Some((pcm, start)) = self.segmenter.open_pcm() else {
            return Ok(());
        };
        let (pcm, start) = (pcm.to_vec(), start);
        let Some(text) = self.transcribe(&pcm).await else {
            self.failed_from_ms = Some(start);
            return Err(Halt::Upstream);
        };
        self.segmenter.partial_sent();
        self.settled_ms = self.settled_ms.max(start + Segmenter::len_ms(&pcm));
        if !text.is_empty() {
            if self.first_partial_ms.is_none() {
                self.first_partial_ms =
                    Some(u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX));
            }
            let payload = wire::partial(self.segments, &text);
            self.send(payload).await;
        }
        Ok(())
    }

    /// Put one block on the debit queue.
    fn debit_block(&mut self, seconds: u64) {
        let block = AudioBlock {
            index: self.blocks_debited,
            seconds,
        };
        self.blocks_debited += 1;
        self.billed_secs += seconds;
        let event = self.usage_event(0, 0);
        self.gateway.usage.debit_block(&event, block);
    }

    /// The usage event of this session, with the audio and the seconds it reports.
    fn usage_event(&self, audio_ms: u64, billed: u64) -> UsageEvent {
        let duration_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let billed_to = self.caller.clone().billed();
        UsageEvent {
            billing: crate::catalogue::Billing::Priced,
            account_id: billed_to.account_id,
            project: billed_to.project,
            model: self.entry.id.clone(),
            provider: self.entry.provider.clone(),
            azp: billed_to.azp,
            thread_id: billed_to.thread_id,
            message_id: billed_to.message_id,
            event_id: self.event_id.clone(),
            occurred_at: self.occurred_at,
            operation: Wire::Transcriptions.operation(),
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: None,
            duration_ms,
            first_token_ms: None,
            trace: None,
            audio_ms: Some(audio_ms),
            billed_seconds: Some(billed),
            upstream_audio_ms: Some(self.upstream_ms),
            segments: Some(self.segments),
            first_partial_ms: self.first_partial_ms,
            input_chars: None,
            audio_bytes: None,
            voice: None,
        }
    }

    /// The end: the finals owed, the reason, the last debit, the usage record, `done` and the close.
    async fn finish(&mut self, mut halt: Halt, obs: &mut crate::telemetry::CallObs) {
        // The finals owed: not to a client that left, and not when the upstream is already down.
        if !matches!(halt, Halt::Cancel | Halt::Upstream)
            && let Some(closed) = self.segmenter.close()
            && let Err(failed) = self.finish_segment(closed).await
        {
            halt = failed;
        }
        match halt {
            Halt::Code(code) => {
                let payload = wire::error(code);
                self.send(payload).await;
            }
            Halt::Upstream => {
                let payload = wire::error(Code::SpeechUnavailable);
                self.send(payload).await;
            }
            Halt::Stop | Halt::Cancel | Halt::Idle => {}
        }

        // What is billed: every sample received, but when the upstream could not read a segment, not the part of it that
        // nothing read. The minutes already debited stand.
        let decoded_ms = ms_of(self.decoded);
        // Full minutes only: the last block, the rest, is put on the queue below and no earlier.
        let debited_ms = self.blocks_debited * AUDIO_BLOCK_SECONDS * 1000;
        let billed_ms = match (halt, self.failed_from_ms) {
            (Halt::Upstream, from) => self
                .settled_ms
                .max(from.unwrap_or(0))
                .max(debited_ms)
                .min(decoded_ms),
            _ => decoded_ms,
        };
        let rest = billed_ms.saturating_sub(debited_ms).div_ceil(1000);
        if rest > 0 {
            self.debit_block(rest);
        }
        let billed = self.billed_secs;
        let billing_id = self.gateway.usage.debits().then(|| self.event_id.clone());
        if self.decoded > 0 {
            let mut event = self.usage_event(decoded_ms, billed);
            event.trace = obs.trace_ids();
            event.duration_ms = obs.timings().0;
            spawn_record(&self.gateway, event, crate::in_flight::Slots::default());
        }
        tracing::info!(
            segments = self.segments,
            billed_seconds = billed,
            reason = halt.word(),
            "a dictation session ended"
        );
        if !matches!(halt, Halt::Cancel) {
            let payload = wire::done(billed, billing_id.as_deref());
            self.send(payload).await;
            if !self.gone {
                close(&mut self.socket, halt.word()).await;
            }
        }
    }
}

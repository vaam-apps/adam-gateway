//! The text-to-speech door: `POST {openai}/audio/speech`, OpenAI's speech API, in front of any provider that speaks
//! `wires: [speech]` (a [`crate::synthesize::Synthesizer`]).
//!
//! The call goes: caller (identity port) -> body -> input length -> model (catalogue) -> voice -> rate limit -> calls in flight ->
//! balance (budget gate) -> upstream call -> the audio forwarded as it arrives -> usage event after, which the debit follows.
//!
//! * **The body** is JSON: `model` and `input` (required), `voice`, `response_format` (`mp3` by default, `opus`, `aac`, `flac`,
//!   `wav`, `pcm`) and `speed` (0.25 to 4). Any other field is refused with a 400 `unsupported_parameter`, as the transcription
//!   door refuses one: ignoring an `instructions` would answer a different question than the one asked. The format is passed to
//!   the upstream as it is; one the upstream does not make is its refusal, passed back.
//! * **The voice** is the caller's, else the model's `defaultVoice`, else none is sent. It must be an identifier
//!   ([`crate::config::is_voice_identifier`]) and, when the model lists `voices`, one of them (400 `invalid_voice`). It is the
//!   only part of the request that goes into the usage record, which is why it is checked.
//! * **The length** is the count of Unicode scalar values of `input` (`str::chars`): not bytes, not UTF-16 units, not graphemes.
//!   `é` typed as one character is 1 and typed as `e` and a combining accent is 2; an emoji is 1. It is the quantity billed. A text
//!   over `speech.synthesis.maxInputChars` is a 400 `input_too_long`, and an empty one a 400 `empty_input`.
//! * **The balance** is asked before the upstream is called, as the text doors ask it: a refusal answers as theirs (402), and no
//!   answer fails closed (503).
//! * **The answer** is the audio bytes with the content type of the format asked (the gateway's word, never the upstream's header),
//!   forwarded chunk by chunk as the upstream sends them. The first chunk is awaited before the answer starts, so an upstream that
//!   dies at once is a 502 and not an empty 200. The gateway counts the bytes and stops an upstream that sends more than
//!   `speech.synthesis.maxAudioBytes` or takes longer than `timeoutSeconds`.
//! * **The debit** is one event on the usage sink (`tts.characters`, the characters, dimension `model`, event id
//!   `<billing_id>:characters`). Its usage record has `operation: speech`, `input_chars`, `audio_bytes` and `voice`. The answer is
//!   audio, so the event's id is the `x-billing-id` header, present when the sink debits. The call is billed when the audio has
//!   been sent to its end, or when the caller leaves early (the provider did the work). It is not billed when the upstream breaks
//!   off, or the gateway cuts it at a limit: the caller has no complete audio.
//! * **Nothing is kept.** The text and the audio are in memory for the call. Neither is written to disk or to a log; the logs
//!   carry the model, the provider and counts only.
//! * **An upstream's refusal** goes back as the text doors send it: its status, its error in OpenAI's shape. No refusal is billed.

use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::Response;
use bytes::Bytes;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::api::{Gateway, caller_of, spawn_record};
use crate::catalogue::ModelKind;
use crate::config::is_voice_identifier;
use crate::error::GatewayError;
use crate::provider::ProviderError;
use crate::signed_agents::SignedCall;
use crate::synthesize::{AudioFormat, SynthesizeError, SynthesizeRequest, SynthesizedAudio};
use crate::telemetry::{InferenceTarget, Outcome};
use crate::tokens::ResponseMeta;
use crate::transcriptions::{pass_back_refusal, refuse};
use crate::usage::UsageEvent;
use crate::wire::Wire;

/// The longest `input`, in characters, when the file names no limit: OpenAI's own limit.
pub const DEFAULT_MAX_INPUT_CHARS: usize = 4096;
/// The most audio one answer may carry, when the file names no limit: 32 MiB.
pub const DEFAULT_MAX_AUDIO_BYTES: usize = 32 << 20;
/// The longest a call may take, when the file names no limit.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// The limits of the door (`speech.synthesis`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SynthesisSettings {
    /// The longest `input`, in Unicode scalar values.
    pub max_input_chars: usize,
    /// The most audio bytes one answer may carry.
    pub max_audio_bytes: usize,
    /// The longest a call may take, from the request to the last byte of audio.
    pub timeout: Duration,
}

impl Default for SynthesisSettings {
    fn default() -> Self {
        Self {
            max_input_chars: DEFAULT_MAX_INPUT_CHARS,
            max_audio_bytes: DEFAULT_MAX_AUDIO_BYTES,
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

impl SynthesisSettings {
    /// The largest request body: `maxInputChars` characters at the most JSON can spend on one (a `\uXXXX\uXXXX` pair, 12 bytes),
    /// and room for the other fields.
    #[must_use]
    pub fn max_body_bytes(&self) -> usize {
        self.max_input_chars.saturating_mul(12).saturating_add(4096)
    }
}

/// The fields the door reads. Any other is refused.
const FIELDS: &str = "`model`, `input`, `voice`, `response_format` and `speed`";

/// A request, checked as far as the body goes.
struct Request {
    model: String,
    input: String,
    voice: Option<String>,
    format: AudioFormat,
    speed: Option<f64>,
}

fn read_body(body: &[u8], max_chars: usize) -> Result<Request, GatewayError> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|_| refuse(400, "invalid_json", "", "The body must be a JSON object."))?;
    let Value::Object(fields) = value else {
        return Err(refuse(
            400,
            "invalid_json",
            "",
            "The body must be a JSON object.",
        ));
    };
    if fields.keys().any(|k| {
        !matches!(
            k.as_str(),
            "model" | "input" | "voice" | "response_format" | "speed"
        )
    }) {
        return Err(refuse(
            400,
            "unsupported_parameter",
            "",
            format!("A field is not supported. This door takes {FIELDS}."),
        ));
    }
    let text = |name: &'static str| -> Result<Option<String>, GatewayError> {
        match fields.get(name) {
            None => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.clone())),
            Some(_) => Err(refuse(
                400,
                "invalid_parameter",
                name,
                format!("`{name}` must be a string."),
            )),
        }
    };
    let model = text("model")?
        .filter(|m| !m.trim().is_empty())
        .ok_or_else(|| refuse(400, "missing_field", "model", "`model` is missing."))?;
    let input = text("input")?
        .ok_or_else(|| refuse(400, "missing_field", "input", "`input` is missing."))?;
    if input.is_empty() {
        return Err(refuse(
            400,
            "empty_input",
            "input",
            "`input` must not be empty.",
        ));
    }
    // Unicode scalar values: the quantity that is billed.
    if input.chars().count() > max_chars {
        return Err(refuse(
            400,
            "input_too_long",
            "input",
            format!(
                "`input` is longer than the {max_chars} characters this gateway accepts in one request."
            ),
        ));
    }
    let voice = text("voice")?;
    if let Some(voice) = &voice
        && !is_voice_identifier(voice)
    {
        return Err(refuse(
            400,
            "invalid_voice",
            "voice",
            "`voice` must be a voice name: letters, digits, `_`, `.` and `-`, 1 to 64 characters.",
        ));
    }
    let format = match text("response_format")?.as_deref() {
        None | Some("") => AudioFormat::Mp3,
        Some(name) => AudioFormat::parse(name).ok_or_else(|| {
            refuse(
                400,
                "unsupported_response_format",
                "response_format",
                "`response_format` must be `mp3`, `opus`, `aac`, `flac`, `wav` or `pcm`.",
            )
        })?,
    };
    let speed = match fields.get("speed") {
        None => None,
        Some(value) => {
            let speed = value.as_f64().filter(|s| (0.25..=4.0).contains(s));
            Some(speed.ok_or_else(|| {
                refuse(
                    400,
                    "invalid_parameter",
                    "speed",
                    "`speed` must be a number from 0.25 to 4.",
                )
            })?)
        }
    };
    Ok(Request {
        model,
        input,
        voice,
        format,
        speed,
    })
}

/// `POST {openai}/audio/speech`.
pub(crate) async fn speak(
    State(gateway): State<Arc<Gateway>>,
    signed: Option<Extension<SignedCall>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut obs = gateway.telemetry.begin(&headers, Wire::Speech);
    let signed = signed.map(|Extension(call)| call);
    match proxy(&gateway, &headers, signed, body, &mut obs).await {
        Ok(response) => response,
        Err(error) => {
            std::mem::take(&mut obs).finish(&Outcome {
                status: error.status().as_u16(),
                error_type: Some(error.code().to_owned()),
                meta: ResponseMeta::default(),
            });
            axum::response::IntoResponse::into_response(error)
        }
    }
}

async fn proxy(
    gateway: &Arc<Gateway>,
    headers: &HeaderMap,
    signed: Option<SignedCall>,
    body: Bytes,
    obs: &mut crate::telemetry::CallObs,
) -> Result<Response, GatewayError> {
    let started = Instant::now();
    let settings = gateway.synthesis;
    // A call without identity is a 401 whatever its body.
    let caller = caller_of(gateway, headers, signed).await?;
    if body.len() > settings.max_body_bytes() {
        return Err(refuse(
            413,
            "request_too_large",
            "input",
            "The request is larger than this gateway accepts.",
        ));
    }
    let request = read_body(&body, settings.max_input_chars)?;
    let input_chars = request.input.chars().count() as u64;
    let entry = gateway
        .catalogue
        .model(Some(&caller), &request.model)
        .await
        .ok_or_else(|| GatewayError::ModelNotFound(request.model.clone()))?;
    if entry.is_own() {
        return Err(GatewayError::OwnModelUnsupported);
    }
    let synthesizer = (entry.extras.kind == ModelKind::Speech)
        .then(|| gateway.synthesizers.get(&entry.provider).cloned())
        .flatten()
        .ok_or(GatewayError::UnsupportedWire)?;
    let voice = request
        .voice
        .clone()
        .or_else(|| entry.extras.default_voice.clone());
    if let Some(voice) = &voice
        && !entry.extras.voices.is_empty()
        && !entry.extras.voices.contains(voice)
    {
        return Err(refuse(
            400,
            "invalid_voice",
            "voice",
            "`voice` is not one of the voices this model offers.",
        ));
    }

    // Before the balance and the upstream: a limited call costs neither (as the text doors order them).
    if let Some(limits) = &gateway.limits {
        limits.admit(&caller, &entry.id).await?;
    }
    let slot = match &gateway.in_flight {
        Some(cap) => cap.admit(&caller).await?,
        None => crate::in_flight::Slots::default(),
    };
    gateway.budget.admit(&caller).await?;

    let forwarded = obs.inference(
        &InferenceTarget {
            provider: synthesizer.target(),
            entry: &entry,
        },
        &json!({"model": entry.provider_model}),
    );
    let deadline = started + settings.timeout;
    let call = synthesizer.synthesize(SynthesizeRequest {
        model: entry.provider_model.clone(),
        input: request.input,
        voice: voice.clone(),
        format: request.format,
        speed: request.speed,
        headers: forwarded,
    });
    let SynthesizedAudio { mut chunks } = match tokio::time::timeout_at(deadline, call).await {
        Err(_) => return Err(GatewayError::Upstream(ProviderError::Timeout)),
        Ok(Ok(audio)) => audio,
        Ok(Err(SynthesizeError::Provider(error))) => return Err(GatewayError::Upstream(error)),
        Ok(Err(SynthesizeError::Refused { status, body })) => {
            drop(slot);
            return Ok(pass_back_refusal(synthesizer.id(), status, body, obs));
        }
    };
    // The first chunk is awaited before the answer starts: an upstream that has nothing to say is a 502, not an empty 200.
    let first = match tokio::time::timeout_at(deadline, chunks.next()).await {
        Err(_) => return Err(GatewayError::Upstream(ProviderError::Timeout)),
        Ok(Err(error)) => return Err(GatewayError::Upstream(error)),
        Ok(Ok(None)) => return Err(GatewayError::Upstream(ProviderError::Interrupted)),
        Ok(Ok(Some(first))) => first,
    };
    if first.len() > settings.max_audio_bytes {
        return Err(GatewayError::Upstream(ProviderError::Interrupted));
    }

    // The call is metered when the audio has been sent: the usage event goes to the sink from the forwarding task.
    let event_id = crate::billing_id::new_billing_id();
    let billing_id = gateway.usage.debits().then(|| event_id.clone());
    let billed_to = caller.billed();
    let event = UsageEvent {
        billing: crate::catalogue::Billing::Priced,
        account_id: billed_to.account_id,
        project: billed_to.project,
        model: entry.id.clone(),
        provider: entry.provider.clone(),
        azp: billed_to.azp,
        thread_id: billed_to.thread_id,
        message_id: billed_to.message_id,
        event_id,
        occurred_at: chrono::Utc::now(),
        operation: Wire::Speech.operation(),
        prompt_tokens: 0,
        completion_tokens: 0,
        total_tokens: 0,
        cached_tokens: 0,
        cache_write_tokens: 0,
        reasoning_tokens: None,
        duration_ms: 0,
        first_token_ms: None,
        trace: obs.trace_ids(),
        audio_ms: None,
        billed_seconds: None,
        upstream_audio_ms: None,
        segments: None,
        first_partial_ms: None,
        input_chars: Some(input_chars),
        audio_bytes: None,
        voice,
    };
    std::mem::take(obs).finish(&Outcome {
        status: 200,
        error_type: None,
        meta: ResponseMeta::default(),
    });

    let (sender, receiver) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    let task_gateway = Arc::clone(gateway);
    let max_bytes = settings.max_audio_bytes;
    tokio::spawn(async move {
        let broken = || std::io::Error::other("the audio was cut off");
        let mut total = first.len();
        let mut caller_left = sender.send(Ok(first)).await.is_err();
        while !caller_left {
            match tokio::time::timeout_at(deadline, chunks.next()).await {
                Ok(Ok(Some(chunk))) => {
                    total += chunk.len();
                    if total > max_bytes {
                        let _ = sender.send(Err(broken())).await;
                        return;
                    }
                    caller_left = sender.send(Ok(chunk)).await.is_err();
                }
                Ok(Ok(None)) => break,
                // The upstream broke off or took too long: the caller has no complete audio, and it is not billed.
                Ok(Err(_)) | Err(_) => {
                    let _ = sender.send(Err(broken())).await;
                    return;
                }
            }
        }
        let event = UsageEvent {
            billing: crate::catalogue::Billing::Priced,
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            audio_bytes: Some(total as u64),
            ..event
        };
        spawn_record(&task_gateway, event, slot);
    });

    let stream = futures_util::stream::unfold(receiver, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let mut response = Response::new(Body::from_stream(stream));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(request.format.content_type()),
    );
    if let Some(id) = billing_id.and_then(|id| HeaderValue::from_str(&id).ok()) {
        response.headers_mut().insert("x-billing-id", id);
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(error: GatewayError) -> (&'static str, u16) {
        match error {
            GatewayError::Audio(refusal) => (refusal.code, refusal.status),
            other => panic!("not an audio refusal: {other}"),
        }
    }

    fn read(body: &Value) -> Result<Request, GatewayError> {
        read_body(body.to_string().as_bytes(), 10)
    }

    #[test]
    fn a_body_with_the_fields_is_read_and_the_defaults_are_mp3_and_no_voice() {
        let plain = read(&json!({"model": "m", "input": "hi"})).unwrap();
        assert_eq!(
            (plain.format, plain.voice, plain.speed),
            (AudioFormat::Mp3, None, None)
        );
        let full = read(&json!({"model": "m", "input": "hi", "voice": "alloy",
            "response_format": "wav", "speed": 1.25}))
        .unwrap();
        assert_eq!(
            (full.format, full.voice.as_deref(), full.speed),
            (AudioFormat::Wav, Some("alloy"), Some(1.25))
        );
    }

    #[test]
    fn a_body_that_is_wrong_is_refused_with_its_code() {
        let bad = |body: Value| code(read(&body).err().unwrap());
        assert_eq!(bad(json!({"input": "hi"})), ("missing_field", 400));
        assert_eq!(bad(json!({"model": "m"})), ("missing_field", 400));
        assert_eq!(
            bad(json!({"model": "m", "input": ""})),
            ("empty_input", 400)
        );
        assert_eq!(
            bad(json!({"model": "m", "input": "hi", "instructions": "x"})),
            ("unsupported_parameter", 400)
        );
        assert_eq!(
            bad(json!({"model": "m", "input": "hi", "stream_format": "sse"})),
            ("unsupported_parameter", 400)
        );
        assert_eq!(
            bad(json!({"model": "m", "input": "hi", "voice": {"id": "voice_1"}})),
            ("invalid_parameter", 400)
        );
        assert_eq!(
            bad(json!({"model": "m", "input": "hi", "voice": "a b"})),
            ("invalid_voice", 400)
        );
        assert_eq!(
            bad(json!({"model": "m", "input": "hi", "response_format": "ogg"})),
            ("unsupported_response_format", 400)
        );
        for speed in [json!(0.1), json!(4.5), json!("2")] {
            assert_eq!(
                bad(json!({"model": "m", "input": "hi", "speed": speed})),
                ("invalid_parameter", 400)
            );
        }
        assert_eq!(
            code(read_body(b"[1]", 10).err().unwrap()),
            ("invalid_json", 400)
        );
        assert_eq!(
            code(read_body(b"not json", 10).err().unwrap()),
            ("invalid_json", 400)
        );
    }

    #[test]
    fn the_length_is_unicode_scalar_values_not_bytes() {
        // The limit is on characters: this text is 10 of them and more than 10 bytes.
        let ten = "héllo wörl";
        assert_eq!(ten.chars().count(), 10);
        assert!(ten.len() > 10);
        assert!(read(&json!({"model": "m", "input": ten})).is_ok());
        let eleven = "你好你好你好你好你好你";
        assert_eq!(
            code(read(&json!({"model": "m", "input": eleven})).err().unwrap()),
            ("input_too_long", 400)
        );
        // An emoji is one scalar value, a combining accent is another.
        assert_eq!("🎉".chars().count(), 1);
        assert_eq!("e\u{301}".chars().count(), 2);
    }

    #[test]
    fn a_refusal_names_no_value_the_caller_sent() {
        let error = read(&json!({"model": "m", "input": "hi", "secret-field-name": 1}))
            .err()
            .unwrap();
        let GatewayError::Audio(refusal) = error else {
            panic!()
        };
        assert!(!refusal.message.contains("secret-field-name"));
    }

    #[test]
    fn the_body_limit_covers_the_longest_text_in_its_most_escaped_form() {
        let settings = SynthesisSettings::default();
        let worst = "\\ud83c\\udf89".len() * settings.max_input_chars;
        assert!(settings.max_body_bytes() >= worst);
    }
}

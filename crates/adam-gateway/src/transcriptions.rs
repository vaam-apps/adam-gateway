//! The speech-to-text door: `POST {openai}/audio/transcriptions`, OpenAI's file API, in front of any provider that speaks
//! `wires: [transcriptions]` (a [`crate::transcribe::Transcriber`]).
//!
//! The call goes: caller (identity port) -> form -> audio length -> model (catalogue) -> transcriber -> rate limit -> calls in
//! flight -> balance (budget gate) -> upstream call -> usage event after, which the debit follows.
//!
//! * **The form** is `file`, `model`, and optionally `language` and `response_format` (`json` by default, `text`,
//!   `verbose_json`). Any other field is refused with a 400: ignoring a `prompt` or a `temperature` would answer a different
//!   question than the one asked.
//! * **The length** is measured by the gateway ([`crate::audio`]), never taken from the upstream: WAV is read, any other format is
//!   a 400 that lists the accepted ones. It is the seconds billed. A request over `speech.transcription.maxSeconds` is a 413
//!   `audio_too_long`; over `maxBodyBytes`, a 413 before the body is read.
//! * **The balance** is asked before the upstream is called, as the text doors ask it: a refusal answers as theirs (402), and no
//!   answer fails closed (503).
//! * **The debit** is one event on the usage sink (`audio.seconds`, the seconds rounded up, dimension `model`). Its usage record
//!   has `operation: transcription`, `audio_ms` and `billed_seconds`. The answer carries the event's id as `billing_id`: in its
//!   `usage` for `json` and `verbose_json`, in the `x-billing-id` header for `text`. A gateway whose sink does not debit has
//!   none.
//! * **Nothing is kept.** The audio and the text are in memory for the call. Neither is written to disk or to a log; the logs
//!   carry the model, the provider and counts only.
//! * **An upstream's refusal** goes back as the text doors send it: its status, its error in OpenAI's shape (`upstream_failure`).
//!   No refusal is billed.

use std::sync::Arc;

use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use serde_json::{Value, json};

use crate::api::{Gateway, caller_of, spawn_record};
use crate::catalogue::ModelKind;
use crate::error::GatewayError;
use crate::multipart::{self, FormError};
use crate::signed_agents::SignedCall;
use crate::telemetry::{InferenceTarget, Outcome};
use crate::tokens::ResponseMeta;
use crate::transcribe::{Audio, TranscribeError, TranscribeRequest, Transcript};
use crate::usage::UsageEvent;
use crate::wire::Wire;

/// The longest audio one request may carry, when the file names no limit.
pub const DEFAULT_MAX_SECONDS: u64 = 120;
/// The largest request body, when the file names no limit: 25 MiB, the limit of OpenAI's own file API.
pub const DEFAULT_MAX_BODY_BYTES: usize = 25 << 20;

/// The limits of the door (`speech.transcription`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpeechSettings {
    /// The longest audio, in seconds.
    pub max_seconds: u64,
    /// The largest request body, in bytes.
    pub max_body_bytes: usize,
}

impl Default for SpeechSettings {
    fn default() -> Self {
        Self {
            max_seconds: DEFAULT_MAX_SECONDS,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        }
    }
}

/// What the door refuses, with a stable `code`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioRefusal {
    /// The HTTP status.
    pub status: u16,
    /// The stable `error.code`.
    pub code: &'static str,
    /// The form's field, or empty.
    pub param: &'static str,
    /// A fixed sentence.
    pub message: String,
}

pub(crate) fn refuse(
    status: u16,
    code: &'static str,
    param: &'static str,
    message: impl Into<String>,
) -> GatewayError {
    GatewayError::Audio(AudioRefusal {
        status,
        code,
        param,
        message: message.into(),
    })
}

/// The answer formats the door writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    Json,
    Text,
    Verbose,
}

/// The form of a request, checked.
struct Request {
    file: Bytes,
    model: String,
    language: Option<String>,
    format: Format,
}

/// The fields the door reads. Any other is refused.
const FIELDS: &str = "`file`, `model`, `language` and `response_format`";

fn read_form(headers: &HeaderMap, body: &Bytes) -> Result<Request, GatewayError> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let parts = multipart::parse(content_type, body).map_err(|error| match error {
        FormError::NotMultipart => refuse(
            400,
            "invalid_content_type",
            "",
            "The request must be multipart/form-data with a boundary.",
        ),
        FormError::TooLarge => refuse(
            400,
            "form_too_large",
            "",
            "The form has more parts, or longer fields, than this door reads.",
        ),
        FormError::Malformed | FormError::BadPart => refuse(
            400,
            "invalid_form",
            "",
            "The multipart form could not be read.",
        ),
    })?;
    let mut file = None;
    let mut model = None;
    let mut language = None;
    let mut format = None;
    for part in parts {
        let text = |part: &multipart::Part, param: &'static str| -> Result<String, GatewayError> {
            if part.is_file {
                return Err(refuse(
                    400,
                    "invalid_form",
                    param,
                    format!("`{param}` is a text field."),
                ));
            }
            String::from_utf8(part.data.to_vec())
                .map(|v| v.trim().to_owned())
                .map_err(|_| {
                    refuse(
                        400,
                        "invalid_form",
                        param,
                        format!("`{param}` is not text."),
                    )
                })
        };
        let (slot_taken, param): (bool, &'static str) = match part.name.as_str() {
            "file" => (file.is_some(), "file"),
            "model" => (model.is_some(), "model"),
            "language" => (language.is_some(), "language"),
            "response_format" => (format.is_some(), "response_format"),
            _ => {
                return Err(refuse(
                    400,
                    "unsupported_parameter",
                    "",
                    format!("A form field is not supported. This door takes {FIELDS}."),
                ));
            }
        };
        if slot_taken {
            return Err(refuse(
                400,
                "invalid_form",
                param,
                format!("`{param}` is sent twice."),
            ));
        }
        match param {
            "file" => {
                if !part.is_file {
                    return Err(refuse(
                        400,
                        "invalid_form",
                        "file",
                        "`file` must be an uploaded file.",
                    ));
                }
                file = Some(part.data);
            }
            "model" => model = Some(text(&part, "model")?),
            "language" => language = Some(text(&part, "language")?),
            _ => format = Some(text(&part, "response_format")?),
        }
    }
    let file = file.ok_or_else(|| refuse(400, "missing_field", "file", "`file` is missing."))?;
    let model = model
        .filter(|m| !m.is_empty())
        .ok_or_else(|| refuse(400, "missing_field", "model", "`model` is missing."))?;
    let language = match language.filter(|l| !l.is_empty()) {
        None => None,
        Some(language) => {
            // ISO 639-1 (`fr`), or a three-letter code; lower case. Checked here so the value that goes upstream is a code.
            if !(2..=3).contains(&language.len())
                || !language.bytes().all(|b| b.is_ascii_lowercase())
            {
                return Err(refuse(
                    400,
                    "invalid_language",
                    "language",
                    "`language` must be an ISO 639-1 code in lower case, such as `fr`.",
                ));
            }
            Some(language)
        }
    };
    let format = match format.as_deref() {
        None | Some("" | "json") => Format::Json,
        Some("text") => Format::Text,
        Some("verbose_json") => Format::Verbose,
        Some(_) => {
            return Err(refuse(
                400,
                "unsupported_response_format",
                "response_format",
                "`response_format` must be `json`, `text` or `verbose_json`.",
            ));
        }
    };
    Ok(Request {
        file,
        model,
        language,
        format,
    })
}

/// `POST {openai}/audio/transcriptions`.
pub(crate) async fn transcribe(
    State(gateway): State<Arc<Gateway>>,
    signed: Option<Extension<SignedCall>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut obs = gateway.telemetry.begin(&headers, Wire::Transcriptions);
    let signed = signed.map(|Extension(call)| call);
    match proxy(&gateway, &headers, signed, body, &mut obs).await {
        Ok(response) => response,
        Err(error) => {
            std::mem::take(&mut obs).finish(&Outcome {
                status: error.status().as_u16(),
                error_type: Some(error.code().to_owned()),
                meta: ResponseMeta::default(),
            });
            error.into_response()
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
    // A call without identity is a 401 whatever its body.
    let caller = caller_of(gateway, headers, signed).await?;
    if body.len() > gateway.speech.max_body_bytes {
        return Err(refuse(
            413,
            "request_too_large",
            "file",
            "The request is larger than this gateway accepts.",
        ));
    }
    let request = read_form(headers, &body)?;
    let measured = crate::audio::measure(&request.file).map_err(|reason| {
        refuse(
            400,
            "unsupported_audio_format",
            "file",
            format!(
                "The audio could not be measured ({reason}). This gateway accepts {}.",
                crate::audio::ACCEPTED
            ),
        )
    })?;
    let max_ms = gateway.speech.max_seconds.saturating_mul(1000);
    if measured.duration_ms > max_ms {
        return Err(refuse(
            413,
            "audio_too_long",
            "file",
            format!(
                "The audio is longer than the {} seconds this gateway accepts in one request.",
                gateway.speech.max_seconds
            ),
        ));
    }
    let entry = gateway
        .catalogue
        .model(Some(&caller), &request.model)
        .await
        .ok_or_else(|| GatewayError::ModelNotFound(request.model.clone()))?;
    if entry.is_own() {
        return Err(GatewayError::OwnModelUnsupported);
    }
    let transcriber = (entry.extras.kind == ModelKind::Transcription)
        .then(|| gateway.transcribers.get(&entry.provider).cloned())
        .flatten()
        .ok_or(GatewayError::UnsupportedWire)?;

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
            provider: transcriber.target(),
            entry: &entry,
        },
        &json!({"model": entry.provider_model}),
    );
    let wants_segments = request.format == Format::Verbose;
    let language_hint = request.language.clone();
    let result = transcriber
        .transcribe(TranscribeRequest {
            audio: Audio::File {
                bytes: request.file,
                content_type: crate::audio::WAV_CONTENT_TYPE.to_owned(),
            },
            model: entry.provider_model.clone(),
            language: request.language,
            segments: wants_segments,
            headers: forwarded,
        })
        .await;
    let transcript = match result {
        Ok(transcript) => transcript,
        Err(TranscribeError::Provider(error)) => return Err(GatewayError::Upstream(error)),
        Err(TranscribeError::Refused { status, body }) => {
            drop(slot);
            return Ok(pass_back_refusal(transcriber.id(), status, body, obs));
        }
    };

    // The call is metered: the usage event goes to the sink from a task of its own, and the debit follows it.
    let event_id = crate::billing_id::new_billing_id();
    let billed = measured.billed_seconds();
    let billing_id = gateway.usage.debits().then(|| event_id.clone());
    let (duration_ms, _) = obs.timings();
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
        operation: Wire::Transcriptions.operation(),
        prompt_tokens: 0,
        completion_tokens: 0,
        total_tokens: 0,
        cached_tokens: 0,
        cache_write_tokens: 0,
        reasoning_tokens: None,
        duration_ms,
        first_token_ms: None,
        trace: obs.trace_ids(),
        audio_ms: Some(measured.duration_ms),
        billed_seconds: Some(billed),
        upstream_audio_ms: None,
        segments: None,
        first_partial_ms: None,
        input_chars: None,
        audio_bytes: None,
        voice: None,
    };
    spawn_record(gateway, event, slot);
    std::mem::take(obs).finish(&Outcome {
        status: 200,
        error_type: None,
        meta: ResponseMeta::default(),
    });
    Ok(render(
        request.format,
        &transcript,
        language_hint.as_deref(),
        measured.duration_ms,
        billed,
        billing_id.as_deref(),
    ))
}

/// An upstream's refusal, logged as the text doors log it, and passed on: not metered, not debited. Shared by the speech doors.
pub(crate) fn pass_back_refusal(
    provider: &str,
    status: u16,
    body: Bytes,
    obs: &mut crate::telemetry::CallObs,
) -> Response {
    let mut status_code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut body = body;
    if let Some(verdict) = crate::upstream_failure::judge(status, &body) {
        crate::upstream_failure::log(provider, status, &verdict, &body);
        status_code = verdict.status;
        if let Some(replacement) = verdict.body {
            body = replacement;
        }
    }
    std::mem::take(obs).finish(&Outcome {
        status: status_code.as_u16(),
        error_type: None,
        meta: ResponseMeta::default(),
    });
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status_code;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

/// The answer in the caller's format.
fn render(
    format: Format,
    transcript: &Transcript,
    hint: Option<&str>,
    audio_ms: u64,
    billed: u64,
    billing_id: Option<&str>,
) -> Response {
    let mut usage = json!({"type": "duration", "seconds": billed});
    crate::billing_id::insert(&mut usage, billing_id);
    let body = match format {
        Format::Text => {
            let mut response = Response::new(Body::from(transcript.text.clone()));
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            if let Some(id) = billing_id.and_then(|id| HeaderValue::from_str(id).ok()) {
                response.headers_mut().insert("x-billing-id", id);
            }
            return response;
        }
        Format::Json => json!({"text": transcript.text, "usage": usage}),
        Format::Verbose => {
            let segments: Vec<Value> = transcript
                .segments
                .iter()
                .enumerate()
                .map(|(id, s)| json!({"id": id, "start": s.start, "end": s.end, "text": s.text}))
                .collect();
            json!({
                "task": "transcribe",
                // The upstream's own word, else the hint, else empty: the gateway invents none.
                "language": transcript.language.as_deref().or(hint).unwrap_or(""),
                // The length the gateway measured, never the upstream's claim.
                "duration": audio_ms as f64 / 1000.0,
                "text": transcript.text,
                "segments": segments,
                "usage": usage,
            })
        }
    };
    axum::Json(body).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcribe::Segment;

    fn headers(content_type: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_str(content_type).unwrap(),
        );
        headers
    }

    fn form(fields: &[(&str, &str)], file: Option<&[u8]>) -> (HeaderMap, Bytes) {
        let mut writer = multipart::FormWriter::new();
        for (name, value) in fields {
            writer.text(name, value);
        }
        if let Some(file) = file {
            writer.file("file", "a.wav", "audio/wav", file);
        }
        let (content_type, body) = writer.finish();
        (headers(&content_type), body)
    }

    fn code(error: GatewayError) -> (&'static str, u16) {
        match error {
            GatewayError::Audio(refusal) => (refusal.code, refusal.status),
            other => panic!("not an audio refusal: {other}"),
        }
    }

    #[test]
    fn a_form_with_the_four_fields_is_read() {
        let (h, b) = form(
            &[
                ("model", "whisper-1"),
                ("language", "fr"),
                ("response_format", "verbose_json"),
            ],
            Some(b"RIFF"),
        );
        let r = read_form(&h, &b).unwrap();
        assert_eq!(
            (r.model.as_str(), r.language.as_deref(), r.format),
            ("whisper-1", Some("fr"), Format::Verbose)
        );
        assert_eq!(&r.file[..], b"RIFF");
        let (h, b) = form(&[("model", "m")], Some(b"x"));
        let r = read_form(&h, &b).unwrap();
        assert_eq!((r.language, r.format), (None, Format::Json));
    }

    #[test]
    fn a_form_that_is_wrong_is_refused_with_its_code() {
        let bad = |fields: &[(&str, &str)], file: Option<&[u8]>| {
            code(read_form_of(fields, file).err().unwrap())
        };
        assert_eq!(bad(&[("model", "m")], None), ("missing_field", 400));
        assert_eq!(bad(&[], Some(b"x")), ("missing_field", 400));
        assert_eq!(
            bad(&[("model", "m"), ("prompt", "p")], Some(b"x")),
            ("unsupported_parameter", 400)
        );
        assert_eq!(
            bad(&[("model", "m"), ("model", "n")], Some(b"x")),
            ("invalid_form", 400)
        );
        assert_eq!(
            bad(&[("model", "m"), ("response_format", "srt")], Some(b"x")),
            ("unsupported_response_format", 400)
        );
        assert_eq!(
            bad(&[("model", "m"), ("language", "French")], Some(b"x")),
            ("invalid_language", 400)
        );
        let json = HeaderMap::new();
        assert_eq!(
            code(read_form(&json, &Bytes::from_static(b"{}")).err().unwrap()),
            ("invalid_content_type", 400)
        );
    }

    fn read_form_of(fields: &[(&str, &str)], file: Option<&[u8]>) -> Result<Request, GatewayError> {
        let (h, b) = form(fields, file);
        read_form(&h, &b)
    }

    #[test]
    fn a_refusal_names_no_value_the_caller_sent() {
        let error = read_form_of(&[("model", "m"), ("secret-field-name", "v")], Some(b"x"))
            .err()
            .unwrap();
        let GatewayError::Audio(refusal) = error else {
            panic!()
        };
        assert!(!refusal.message.contains("secret-field-name"));
    }

    #[test]
    fn the_formats_are_the_callers_and_the_text_one_has_the_id_in_a_header() {
        let transcript = Transcript {
            text: "Hello.".into(),
            language: Some("en".into()),
            segments: vec![Segment {
                start: 0.0,
                end: 1.0,
                text: "Hello.".into(),
            }],
        };
        let json = render(Format::Json, &transcript, None, 1500, 2, Some("b-1"));
        assert_eq!(json.headers()[header::CONTENT_TYPE], "application/json");
        let text = render(Format::Text, &transcript, None, 1500, 2, Some("b-1"));
        assert_eq!(
            text.headers()[header::CONTENT_TYPE],
            "text/plain; charset=utf-8"
        );
        assert_eq!(text.headers()["x-billing-id"], "b-1");
        let none = render(Format::Text, &transcript, None, 1500, 2, None);
        assert!(none.headers().get("x-billing-id").is_none());
    }
}

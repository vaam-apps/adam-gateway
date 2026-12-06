//! The `Transcriber` port: speech to text, whatever the upstream. A model of the catalogue whose `kind` is `transcription` is
//! served by a transcriber of its provider, the way a text model is served by a `ModelProvider`. The gateway never knows where
//! a model runs: a hosted API, or a whisper.cpp server on the operator's own machines, is one `baseUrl` and one adapter.
//!
//! * **The input** is audio in one of two forms ([`Audio`]): a whole file as the caller sent it, or raw PCM (16 kHz, mono,
//!   signed 16-bit little endian), which is what a live session produces. Both are carried by the same call, so the live
//!   session of the next slice reuses this port as it is.
//! * **The output** is the text, and optionally the segments with their times ([`Transcript`]).
//! * **The adapters**, one per upstream API: [`crate::provider_openai_audio::OpenAiAudio`] (`POST {baseUrl}/audio/transcriptions`) and
//!   [`crate::provider_whispercpp::WhisperCpp`] (`POST {baseUrl}/inference`). Each builds its request and reads its answer; the
//!   HTTP, the key and the timeouts are [`Upstream`], shared.
//! * **A refusal** of the upstream (a 4xx or 5xx) is [`TranscribeError::Refused`]: its status and a body already in OpenAI's
//!   error shape, passed to the caller the way the text doors pass a provider's refusal.
//!
//! Nothing is kept: the audio and the text live in memory for the length of the call. Neither is logged.

use std::time::Duration;

use async_trait::async_trait;
use axum::http::{HeaderName, HeaderValue};
use bytes::Bytes;
use serde_json::Value;

use crate::provider::{ProviderError, ProviderTarget, UpstreamTransport, classify};

/// Audio to transcribe.
#[derive(Clone, Debug)]
pub enum Audio {
    /// Raw PCM: 16 kHz, mono, signed 16-bit little endian, with no header.
    Pcm16kMono(Bytes),
    /// A whole file as the caller sent it, with its content type (`audio/wav`).
    File {
        /// The file's bytes.
        bytes: Bytes,
        /// Its media type, as the gateway names it (never the caller's header).
        content_type: String,
    },
}

impl Audio {
    /// The file an upstream's API takes: its bytes, its media type and a file name whose extension says the format (an upstream
    /// guesses the format from it). The name is the gateway's, never the caller's.
    #[must_use]
    pub fn as_file(&self) -> (Bytes, String, &'static str) {
        match self {
            Self::Pcm16kMono(pcm) => (
                crate::audio::wav_of_pcm(pcm),
                crate::audio::WAV_CONTENT_TYPE.to_owned(),
                "audio.wav",
            ),
            Self::File {
                bytes,
                content_type,
            } => (
                bytes.clone(),
                content_type.clone(),
                match content_type.as_str() {
                    "audio/wav" => "audio.wav",
                    "audio/ogg" => "audio.ogg",
                    "audio/mpeg" => "audio.mp3",
                    "audio/flac" => "audio.flac",
                    "audio/webm" => "audio.webm",
                    "audio/mp4" => "audio.m4a",
                    _ => "audio.bin",
                },
            ),
        }
    }
}

/// One call.
#[derive(Clone, Debug)]
pub struct TranscribeRequest {
    /// The audio.
    pub audio: Audio,
    /// The model, by the provider's own name for it.
    pub model: String,
    /// The language the caller says is spoken (ISO 639-1, `fr`), when it says. Without it the upstream detects it.
    pub language: Option<String>,
    /// Whether the caller wants the segments with their times. An adapter asks its upstream for them only then.
    pub segments: bool,
    /// Headers to send (`traceparent`), already filtered.
    pub headers: Vec<(HeaderName, HeaderValue)>,
}

/// A stretch of the audio and its text.
#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    /// Where it starts, in seconds.
    pub start: f64,
    /// Where it ends, in seconds.
    pub end: f64,
    /// What was said.
    pub text: String,
}

/// What the upstream heard.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Transcript {
    /// The text, with no leading or trailing blank.
    pub text: String,
    /// The language the upstream says it detected, when it says.
    pub language: Option<String>,
    /// The segments, when they were asked for and the upstream gave them.
    pub segments: Vec<Segment>,
}

/// A call that did not give a transcript.
#[derive(Debug)]
pub enum TranscribeError {
    /// The upstream refused (a 4xx or 5xx): its status and a body in OpenAI's error shape.
    Refused {
        /// The upstream's status.
        status: u16,
        /// The body, already in OpenAI's error shape.
        body: Bytes,
    },
    /// No answer came, or the answer could not be read.
    Provider(ProviderError),
}

impl From<ProviderError> for TranscribeError {
    fn from(error: ProviderError) -> Self {
        Self::Provider(error)
    }
}

/// The transcriber port.
#[async_trait]
pub trait Transcriber: Send + Sync {
    /// The name the configuration gives its provider.
    fn id(&self) -> &str;

    /// What telemetry names it by: `gen_ai.provider.name`, `server.address`, `server.port`.
    fn target(&self) -> &ProviderTarget;

    /// Transcribe one piece of audio.
    ///
    /// # Errors
    /// [`TranscribeError::Refused`] when the upstream answers with an error status, [`TranscribeError::Provider`] when
    /// it does not answer or answers what cannot be read.
    async fn transcribe(&self, request: TranscribeRequest) -> Result<Transcript, TranscribeError>;
}

/// The HTTP side every adapter shares: the client, the base URL, the key. No redirect is followed (it would send the key
/// elsewhere).
pub struct Upstream {
    id: String,
    base_url: String,
    key: Option<String>,
    target: ProviderTarget,
    client: reqwest::Client,
}

/// What an upstream answered: the status, the content type, the body.
pub struct Reply {
    /// The status.
    pub status: u16,
    /// The `content-type`.
    pub content_type: Option<String>,
    /// The body.
    pub body: Bytes,
}

/// The most bytes of an upstream's answer the gateway reads: a transcript is text, and nothing here is near it.
const MAX_REPLY: usize = 16 << 20;

/// An upstream's answer whose body has not been read: the status, the content type and the response itself, so a caller can
/// forward the body as it arrives.
pub struct OpenReply {
    /// The status.
    pub status: u16,
    /// The `content-type`.
    pub content_type: Option<String>,
    /// The response, body unread.
    pub response: reqwest::Response,
}

/// The most bytes of an upstream's error answer the gateway reads.
const MAX_ERROR_BODY: usize = 1 << 20;

impl OpenReply {
    /// The body of an error answer, at most [`MAX_ERROR_BODY`] bytes of it.
    ///
    /// # Errors
    /// A [`ProviderError`] when the body breaks off.
    pub async fn error_body(mut self) -> Result<Bytes, ProviderError> {
        let mut body = Vec::new();
        while let Some(chunk) = self.response.chunk().await.map_err(classify)? {
            body.extend_from_slice(&chunk);
            if body.len() >= MAX_ERROR_BODY {
                body.truncate(MAX_ERROR_BODY);
                break;
            }
        }
        Ok(Bytes::from(body))
    }
}

impl Upstream {
    /// An upstream at `base_url`. `read_timeout` bounds the wait for the answer.
    ///
    /// # Errors
    /// When the HTTP client cannot be built.
    pub fn new(
        id: String,
        base_url: &str,
        key: Option<String>,
        genai_name: String,
        read_timeout: Duration,
    ) -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(read_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let url = reqwest::Url::parse(base_url).ok();
        let target = ProviderTarget {
            name: genai_name,
            address: url
                .as_ref()
                .and_then(|u| u.host_str())
                .unwrap_or_default()
                .to_owned(),
            port: url
                .as_ref()
                .and_then(reqwest::Url::port_or_known_default)
                .unwrap_or(0),
            transport: UpstreamTransport::Sse,
        };
        Ok(Self {
            id,
            base_url: base_url.trim_end_matches('/').to_owned(),
            key,
            target,
            client,
        })
    }

    /// The provider's id.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The provider's telemetry target.
    #[must_use]
    pub fn target(&self) -> &ProviderTarget {
        &self.target
    }

    /// `POST {baseUrl}{path}` with a JSON body, the key as a bearer token. The answer's headers are read and its body is not:
    /// text to speech forwards the audio as it arrives.
    ///
    /// # Errors
    /// A [`ProviderError`] when no answer came.
    pub async fn post_json_open(
        &self,
        path: &str,
        body: Bytes,
        headers: Vec<(HeaderName, HeaderValue)>,
    ) -> Result<OpenReply, ProviderError> {
        let mut call = self
            .client
            .post(format!("{}{path}", self.base_url))
            .header(axum::http::header::CONTENT_TYPE, "application/json");
        for (name, value) in headers {
            call = call.header(name, value);
        }
        if let Some(key) = &self.key {
            let mut value = HeaderValue::from_str(&format!("Bearer {key}"))
                .map_err(|_| ProviderError::Unreachable)?;
            value.set_sensitive(true);
            call = call.header(axum::http::header::AUTHORIZATION, value);
        }
        let response = call.body(body).send().await.map_err(classify)?;
        Ok(OpenReply {
            status: response.status().as_u16(),
            content_type: response
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
            response,
        })
    }

    /// `POST {baseUrl}{path}` with a multipart body, the key as a bearer token.
    ///
    /// # Errors
    /// A [`ProviderError`] when no answer came.
    pub async fn post_form(
        &self,
        path: &str,
        form: (String, Bytes),
        headers: Vec<(HeaderName, HeaderValue)>,
    ) -> Result<Reply, ProviderError> {
        let (content_type, body) = form;
        let mut call = self
            .client
            .post(format!("{}{path}", self.base_url))
            .header(axum::http::header::CONTENT_TYPE, content_type);
        for (name, value) in headers {
            call = call.header(name, value);
        }
        if let Some(key) = &self.key {
            let mut value = HeaderValue::from_str(&format!("Bearer {key}"))
                .map_err(|_| ProviderError::Unreachable)?;
            value.set_sensitive(true);
            call = call.header(axum::http::header::AUTHORIZATION, value);
        }
        let response = call.body(body).send().await.map_err(classify)?;
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = response.bytes().await.map_err(classify)?;
        if body.len() > MAX_REPLY {
            return Err(ProviderError::Interrupted);
        }
        Ok(Reply {
            status,
            content_type,
            body,
        })
    }
}

/// An upstream's error answer as OpenAI's error object, from whatever shape it came in (OpenAI's `{"error": {...}}`, a
/// validation `{"detail": [...]}`, whisper.cpp's `{"error": "..."}`), through the same readers the text adapters use.
#[must_use]
pub fn refusal(status: u16, body: &[u8]) -> TranscribeError {
    TranscribeError::Refused {
        status,
        body: refusal_body(status, body),
    }
}

/// The body of [`refusal`]: an upstream's error answer as OpenAI's error object. The speech adapters use it too.
#[must_use]
pub fn refusal_body(status: u16, body: &[u8]) -> Bytes {
    let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let error = crate::chat::nested_error(status, &parsed)
        .or_else(|| crate::chat::detail_error(status, &parsed))
        .unwrap_or_else(|| crate::chat::unreadable_error(status));
    Bytes::from(error.to_string())
}

/// The text of an upstream's answer, with the blanks at its ends cut (whisper.cpp starts a transcript with a space).
#[must_use]
pub fn clean(text: &str) -> String {
    text.trim().to_owned()
}

/// The segments of a `verbose_json` answer (`start`, `end` and `text`, which OpenAI and whisper.cpp both write), when it has them.
#[must_use]
pub fn segments_of(answer: &Value) -> Vec<Segment> {
    answer
        .get("segments")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some(Segment {
                        start: item.get("start")?.as_f64()?,
                        end: item.get("end")?.as_f64()?,
                        text: clean(item.get("text")?.as_str()?),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_pcm_input_is_a_wav_file_for_the_upstream_and_a_file_keeps_its_type() {
        let (bytes, content_type, name) = Audio::Pcm16kMono(Bytes::from(vec![0; 64])).as_file();
        assert_eq!((content_type.as_str(), name), ("audio/wav", "audio.wav"));
        assert_eq!(&bytes[..4], b"RIFF");
        let file = Audio::File {
            bytes: Bytes::from_static(b"x"),
            content_type: "audio/ogg".into(),
        };
        assert_eq!(file.as_file().2, "audio.ogg");
    }

    #[test]
    fn every_error_shape_of_an_upstream_becomes_openai_s() {
        let read = |status, body: &[u8]| match refusal(status, body) {
            TranscribeError::Refused { status: s, body } => {
                assert_eq!(s, status);
                serde_json::from_slice::<Value>(&body).unwrap()
            }
            TranscribeError::Provider(_) => panic!("a refusal"),
        };
        let nested = read(
            400,
            br#"{"error":{"message":"bad file","type":"invalid_request_error","code":"bad_file"}}"#,
        );
        assert_eq!(nested["error"]["message"], "bad file");
        assert_eq!(nested["error"]["code"], "bad_file");
        let plain = read(400, br#"{"error":"failed to read audio data"}"#);
        assert_eq!(plain["error"]["message"], "failed to read audio data");
        assert_eq!(plain["error"]["type"], "invalid_request_error");
        let detail = read(
            422,
            br#"{"detail":[{"loc":["body","file"],"msg":"field required","type":"missing"}]}"#,
        );
        assert_eq!(detail["error"]["param"], "file");
        assert_eq!(read(502, b"<html>")["error"]["type"], "api_error");
    }

    #[test]
    fn segments_are_read_with_their_times_and_a_broken_one_is_left_out() {
        let answer = json!({"segments": [
            {"id": 0, "start": 0.0, "end": 1.5, "text": " Hello"},
            {"id": 1, "start": 1.5, "text": "no end"},
            {"id": 2, "start": 1.5, "end": 2.0, "text": " world "}]});
        assert_eq!(
            segments_of(&answer),
            vec![
                Segment {
                    start: 0.0,
                    end: 1.5,
                    text: "Hello".into()
                },
                Segment {
                    start: 1.5,
                    end: 2.0,
                    text: "world".into()
                },
            ]
        );
        assert!(segments_of(&json!({"text": "x"})).is_empty());
    }
}

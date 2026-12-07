//! The OpenAI speech API for text to speech (`upstreamWire: openai_speech`): `POST {baseUrl}/audio/speech`, JSON in, audio bytes
//! out. OpenAI, DeepInfra and several self-hosted servers speak it. The provider type is [`OpenAiSpeech`], a
//! [`crate::synthesize::Synthesizer`].
//!
//! What it relies on, each with where it was read:
//!
//! - The body is JSON: `model` and `input` (required), `voice` (required by OpenAI), `response_format` (`mp3` by default; `opus`,
//!   `aac`, `flac`, `wav` and `pcm` also exist), `speed` (default 1, 0.25 to 4), and, for newer OpenAI models, `instructions` and
//!   `stream_format`. *Verified 2026-12-06*, OpenAI's API reference, "Create speech". The gateway sends `model`, `input`,
//!   `voice` when there is one, `response_format` always (so the answer's type is known) and `speed` when given. It sends no
//!   `instructions` and no `stream_format`: the door refuses them.
//! - `input` is at most 4096 characters. *Verified 2026-12-06*, the same page. The door's own limit is `speech.synthesis.maxInputChars`.
//! - The answer is the audio itself (the page lists `application/octet-stream`), a stream the caller may read as it comes.
//!   *Verified 2026-12-06*, the same page. The gateway therefore names the content type from the format it asked for, and
//!   treats a 200 whose type is JSON or text as unreadable (no audio is ever JSON).
//! - An error is OpenAI's `{"error": {...}}` with status 400, 401, 429 or 5xx; every shape is read into OpenAI's.
//!   *Verified 2026-12-06*, OpenAI's API reference (error object). DeepInfra's own errors are `{"detail": ...}`, read too.
//! - **DeepInfra** documents the same call: `POST /v1/audio/speech` on `api.deepinfra.com`, body `OpenAITextToSpeechIn` with
//!   `model`, `input`, `voice` (a preset or a voice id), `response_format` in `mp3`, `opus`, `flac`, `wav`, `pcm` (default
//!   `wav`; **no `aac`**), `speed` 0.25 to 4, and extras (`service_tier`, `fail_fast`, `extra_body`) the gateway does not
//!   send. *Verified 2026-12-06*, docs.deepinfra.com, "Openai Audio Speech". Its OpenAI-compatible base URL is
//!   `https://api.deepinfra.com/v1/openai`, which gives `/v1/openai/audio/speech`: that path answers 401 `missing API key`
//!   without a key, as `/v1/audio/speech` does, and `/v1/openai/<unknown>` answers 404. *Observed 2026-12-06*, one call each,
//!   with no key. So **this one adapter serves DeepInfra, and no `deepinfra_tts` adapter is needed**.
//! - The answer from DeepInfra's `/v1/openai/audio/speech` is the audio bytes. *Verified 2026-12-07*, a live call through the
//!   gateway (6.8.0): this adapter, model `hexgrad/Kokoro-82M`, `response_format` `mp3` and no `voice`. DeepInfra answered 200
//!   with raw MP3 bytes, content type `audio/mpeg`, about 9 KB for an 18-character input. The adapter needs no DeepInfra code.
//!   (The native page for `hexgrad/Kokoro-82M` shows a JSON answer with an `audio` field. That is the native
//!   `/v1/inference/<model>` API, which the gateway does not call.)
//! - *Unverified* for DeepInfra: which `response_format` each other model makes (only `mp3` from `hexgrad/Kokoro-82M` was
//!   tried); the voices of `hexgrad/Kokoro-82M` (its page lists none, and the call above sent none);
//!   `ResembleAI/chatterbox-multilingual` takes a custom voice id
//!   (DeepInfra's voice-creation call, `POST /v1/voices/add`) and its page lists no preset; `Qwen/Qwen3-TTS` lists nine
//!   presets (Vivian, Serena, Uncle_Fu, Dylan, Eric, Ryan, Aiden, Ono_Anna, Sohee) and output in wav, mp3, flac and pcm. An
//!   operator lists the voices a model accepts in `models[].voices`; the gateway checks nothing else about them.
//! - *Unverified*: that a self-hosted server (vLLM-based, Kokoro-FastAPI, and the like) answers as OpenAI does. The adapter relies on
//!   the status and on the body being audio, and nothing more.

use async_trait::async_trait;
use bytes::Bytes;
use serde_json::{Map, Value};

use crate::provider::{ProviderError, ProviderTarget};
use crate::synthesize::{
    AudioChunks, SynthesizeError, SynthesizeRequest, SynthesizedAudio, Synthesizer,
};
use crate::transcribe::{Upstream, refusal_body};

/// The path below the base URL.
pub const PATH: &str = "/audio/speech";

/// A provider that speaks OpenAI's speech API.
pub struct OpenAiSpeech {
    upstream: Upstream,
}

impl OpenAiSpeech {
    /// A synthesizer over `upstream`.
    #[must_use]
    pub fn new(upstream: Upstream) -> Self {
        Self { upstream }
    }

    /// The JSON body of a call: the fields in the order the API lists them.
    #[must_use]
    pub fn body(request: &SynthesizeRequest) -> Bytes {
        let mut body = Map::new();
        body.insert("model".into(), Value::String(request.model.clone()));
        body.insert("input".into(), Value::String(request.input.clone()));
        if let Some(voice) = &request.voice {
            body.insert("voice".into(), Value::String(voice.clone()));
        }
        body.insert(
            "response_format".into(),
            Value::String(request.format.as_str().to_owned()),
        );
        if let Some(speed) = request.speed {
            body.insert("speed".into(), serde_json::json!(speed));
        }
        Bytes::from(Value::Object(body).to_string())
    }

    /// Whether the type of a 200 answer can be audio: anything but JSON and text, or no type at all.
    #[must_use]
    pub fn is_audio_type(content_type: Option<&str>) -> bool {
        let Some(content_type) = content_type else {
            return true;
        };
        let essence = content_type
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        !(essence.starts_with("text/") || essence.contains("json") || essence == "application/xml")
    }
}

/// The chunks of a `reqwest` answer.
struct Chunks(reqwest::Response);

#[async_trait]
impl AudioChunks for Chunks {
    async fn next(&mut self) -> Result<Option<Bytes>, ProviderError> {
        self.0.chunk().await.map_err(crate::provider::classify)
    }
}

#[async_trait]
impl Synthesizer for OpenAiSpeech {
    fn id(&self) -> &str {
        self.upstream.id()
    }

    fn target(&self) -> &ProviderTarget {
        self.upstream.target()
    }

    async fn synthesize(
        &self,
        request: SynthesizeRequest,
    ) -> Result<SynthesizedAudio, SynthesizeError> {
        let body = Self::body(&request);
        let reply = self
            .upstream
            .post_json_open(PATH, body, request.headers)
            .await?;
        if reply.status >= 400 {
            let status = reply.status;
            let body = reply.error_body().await?;
            return Err(SynthesizeError::Refused {
                status,
                body: refusal_body(status, &body),
            });
        }
        if !Self::is_audio_type(reply.content_type.as_deref()) {
            return Err(SynthesizeError::Provider(ProviderError::Interrupted));
        }
        Ok(SynthesizedAudio {
            chunks: Box::new(Chunks(reply.response)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synthesize::AudioFormat;

    fn request(voice: Option<&str>, speed: Option<f64>) -> SynthesizeRequest {
        SynthesizeRequest {
            model: "tts-test".into(),
            input: "Bonjour, ça va ?".into(),
            voice: voice.map(str::to_owned),
            format: AudioFormat::Opus,
            speed,
            headers: Vec::new(),
        }
    }

    #[test]
    fn the_body_has_the_model_the_text_and_the_format_and_a_voice_and_speed_only_when_given() {
        let plain: Value =
            serde_json::from_slice(&OpenAiSpeech::body(&request(None, None))).unwrap();
        assert_eq!(
            plain,
            serde_json::json!({"model": "tts-test", "input": "Bonjour, ça va ?", "response_format": "opus"})
        );
        let full: Value =
            serde_json::from_slice(&OpenAiSpeech::body(&request(Some("alloy"), Some(1.5))))
                .unwrap();
        assert_eq!(full["voice"], "alloy");
        assert_eq!(full["speed"], 1.5);
        assert!(full.get("instructions").is_none() && full.get("stream_format").is_none());
    }

    #[test]
    fn a_json_or_text_answer_is_not_audio_and_an_untyped_or_octet_one_is() {
        for audio in [
            None,
            Some("audio/mpeg"),
            Some("application/octet-stream"),
            Some("audio/wav; charset=binary"),
        ] {
            assert!(OpenAiSpeech::is_audio_type(audio), "{audio:?}");
        }
        for not_audio in [
            Some("application/json"),
            Some("application/json; charset=utf-8"),
            Some("text/html"),
            Some("TEXT/PLAIN"),
        ] {
            assert!(!OpenAiSpeech::is_audio_type(not_audio), "{not_audio:?}");
        }
    }
}

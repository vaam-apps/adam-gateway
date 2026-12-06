//! The `Synthesizer` port: text to speech, whatever the upstream. A model of the catalogue whose `kind` is `speech` is served
//! by a synthesizer of its provider, the way a transcription model is served by a `Transcriber`. The gateway never knows where
//! a model runs: a hosted API, or a server on the operator's own machines, is one `baseUrl` and one adapter.
//!
//! * **The input** is the text, a model by the provider's own name, an optional voice (an identifier the door has checked), the
//!   audio format and an optional speed ([`SynthesizeRequest`]).
//! * **The output** is the audio as the upstream sends it, chunk by chunk ([`SynthesizedAudio`]). The door forwards the chunks
//!   as they arrive, so a long text starts to play before it is finished, and counts the bytes. An adapter never buffers the
//!   whole answer.
//! * **The adapters**, one per upstream API: [`crate::provider_openai_speech::OpenAiSpeech`] (`POST {baseUrl}/audio/speech`).
//!   The HTTP, the key and the timeouts are [`crate::transcribe::Upstream`], shared with the transcription adapters.
//! * **A refusal** of the upstream (a 4xx or 5xx) is [`SynthesizeError::Refused`]: its status and a body already in OpenAI's
//!   error shape, passed to the caller the way the text doors pass a provider's refusal.
//!
//! Nothing is kept: the text and the audio live in memory for the length of the call. Neither is logged.

use async_trait::async_trait;
use axum::http::{HeaderName, HeaderValue};
use bytes::Bytes;

use crate::provider::{ProviderError, ProviderTarget};

/// The audio formats of OpenAI's speech API (`response_format`). The door passes the one the caller asked for and the upstream
/// refuses one it does not make.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioFormat {
    /// MP3, the default.
    Mp3,
    /// Opus.
    Opus,
    /// AAC.
    Aac,
    /// FLAC.
    Flac,
    /// WAV.
    Wav,
    /// Raw PCM: signed 16-bit little endian, mono, at the model's own rate (OpenAI: 24 kHz).
    Pcm,
}

impl AudioFormat {
    /// The format named by `response_format`, or `None` for a name the door does not pass.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "mp3" => Self::Mp3,
            "opus" => Self::Opus,
            "aac" => Self::Aac,
            "flac" => Self::Flac,
            "wav" => Self::Wav,
            "pcm" => Self::Pcm,
            _ => return None,
        })
    }

    /// The `response_format` value sent upstream.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Opus => "opus",
            Self::Aac => "aac",
            Self::Flac => "flac",
            Self::Wav => "wav",
            Self::Pcm => "pcm",
        }
    }

    /// The `content-type` the gateway answers with. It is the gateway's own word for the format asked, never the upstream's header
    /// (OpenAI answers `application/octet-stream`, and a self-hosted server may answer anything).
    #[must_use]
    pub fn content_type(self) -> &'static str {
        match self {
            Self::Mp3 => "audio/mpeg",
            Self::Opus => "audio/opus",
            Self::Aac => "audio/aac",
            Self::Flac => "audio/flac",
            Self::Wav => "audio/wav",
            Self::Pcm => "audio/pcm",
        }
    }
}

/// One call.
#[derive(Clone, Debug)]
pub struct SynthesizeRequest {
    /// The model, by the provider's own name for it.
    pub model: String,
    /// The text to speak.
    pub input: String,
    /// The voice, when there is one: the caller's, else the model's default. Sent as given.
    pub voice: Option<String>,
    /// The audio format to ask for.
    pub format: AudioFormat,
    /// The speed (0.25 to 4), when the caller gave one.
    pub speed: Option<f64>,
    /// Headers to send (`traceparent`), already filtered.
    pub headers: Vec<(HeaderName, HeaderValue)>,
}

/// The body of an upstream's audio, read one chunk at a time.
#[async_trait]
pub trait AudioChunks: Send {
    /// The next chunk, `None` at the end.
    ///
    /// # Errors
    /// A [`ProviderError`] when the answer breaks off or times out.
    async fn next(&mut self) -> Result<Option<Bytes>, ProviderError>;
}

/// An audio answer, its body not yet read.
pub struct SynthesizedAudio {
    /// The body.
    pub chunks: Box<dyn AudioChunks>,
}

/// A call that did not give audio.
#[derive(Debug)]
pub enum SynthesizeError {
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

impl From<ProviderError> for SynthesizeError {
    fn from(error: ProviderError) -> Self {
        Self::Provider(error)
    }
}

/// The synthesizer port.
#[async_trait]
pub trait Synthesizer: Send + Sync {
    /// The name the configuration gives its provider.
    fn id(&self) -> &str;

    /// What telemetry names it by: `gen_ai.provider.name`, `server.address`, `server.port`.
    fn target(&self) -> &ProviderTarget;

    /// Start one synthesis: the upstream's answer headers are read, its audio is not.
    ///
    /// # Errors
    /// [`SynthesizeError::Refused`] when the upstream answers with an error status, [`SynthesizeError::Provider`] when
    /// it does not answer or answers what is not audio.
    async fn synthesize(
        &self,
        request: SynthesizeRequest,
    ) -> Result<SynthesizedAudio, SynthesizeError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_format_round_trips_and_an_unknown_one_is_not_passed() {
        for name in ["mp3", "opus", "aac", "flac", "wav", "pcm"] {
            let format = AudioFormat::parse(name).unwrap();
            assert_eq!(format.as_str(), name);
            assert!(format.content_type().starts_with("audio/"));
        }
        assert_eq!(AudioFormat::parse("MP3"), None);
        assert_eq!(AudioFormat::parse("ogg"), None);
        assert_eq!(AudioFormat::Mp3.content_type(), "audio/mpeg");
    }
}

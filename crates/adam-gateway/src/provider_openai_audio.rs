//! The OpenAI file API for speech to text (`upstreamWire: openai_transcriptions`): `POST {baseUrl}/audio/transcriptions`, a
//! multipart form. OpenAI, DeepInfra, Groq and whisper.cpp's OpenAI-compatible server speak it. The provider type is
//! [`OpenAiAudio`], a [`crate::transcribe::Transcriber`].
//!
//! What it relies on, each with where it was read:
//!
//! - The form's fields are `file` (required), `model` (required), `language` (an ISO 639-1 code, optional) and
//!   `response_format` (`json` by default; `text`, `srt`, `verbose_json` and `vtt` also exist). *Verified 2026-12-06*, OpenAI's
//!   OpenAPI document, `createTranscription` (`CreateTranscriptionRequest`). The gateway sends those four and no other.
//! - `file` is one of flac, mp3, mp4, mpeg, mpga, m4a, ogg, wav, webm; the upstream tells the format by the file name's extension
//!   and the bytes. *Verified 2026-12-06*, the same document. The file name is the gateway's (`audio.wav`), never the caller's.
//! - The answer for `json` is `{"text": "..."}`, and for `verbose_json` it also has `language`, `duration` and `segments` with `start`,
//!   `end` and `text`. *Verified 2026-12-06*, the same document (`CreateTranscriptionResponseJson`, `...VerboseJson`).
//! - Some models answer `json` only: `verbose_json` (the segments) is for a model that supports it (`whisper-1` does). *Unverified*
//!   per model: the adapter asks for `verbose_json` only when the caller asked for segments, and passes the upstream's refusal back.
//! - An error is OpenAI's `{"error": {"message", "type", "param", "code"}}`, with status 400, 401, 413, 500 or 502; a 403 may be plain
//!   text and a 429 or 503 may have no body. *Verified 2026-12-06*, the same document. Every shape is read into OpenAI's.
//! - The 25 MB file limit is OpenAI's own (413). *Verified 2026-12-06*, the same document. The door's own limit is the file's.
//! - The answer's `usage` (tokens or duration) is not read: the gateway bills the audio's length, which it measured itself.
//! - **DeepInfra** documents the same call at `https://api.deepinfra.com/v1/openai/audio/transcriptions`: a multipart form with
//!   `file`, `model`, `language`, `prompt`, `response_format` (`json` by default; `verbose_json`, `diarized_json`, `text`, `srt`,
//!   `vtt`), `temperature` and `timestamp_granularities[]`, answering `{"text", "segments"}`. *Verified 2026-12-06*,
//!   docs.deepinfra.com, "Speech Recognition" and "Openai Audio Transcriptions". That path answers 401 `missing API key` without a
//!   key, and `/v1/openai/<unknown>` answers 404. *Observed 2026-12-06*, one call each, with no key. So the form this adapter sends
//!   (`file`, `model`, `language`, `response_format`) is one DeepInfra takes, with `baseUrl: https://api.deepinfra.com/v1/openai`,
//!   and **no other path or shape is needed**. (Its native `POST /v1/inference/<model>` takes the file as `audio` instead, and
//!   is not called.)
//! - *Unverified*, no key to try: which models DeepInfra serves on that path. Its pages for `openai/whisper-large-v3-turbo`,
//!   `Qwen/Qwen3-ASR-1.7B` and `mistralai/Voxtral-Mini-3B-2507` show their native call and an "OpenAI Speech-to-Text" tab whose
//!   content could not be read, and the speech page names only `openai/whisper-large-v3` and a Nemotron model. Whether each
//!   makes `verbose_json` (the segments) is also unverified: the adapter asks for it only when the caller does.
//! - Other providers' answers (Groq, whisper.cpp's compatible server) are the same shape by their own claim: *unverified*.

use async_trait::async_trait;
use serde_json::Value;

use crate::multipart::FormWriter;
use crate::provider::{ProviderError, ProviderTarget};
use crate::transcribe::{
    TranscribeError, TranscribeRequest, Transcriber, Transcript, Upstream, clean, refusal,
    segments_of,
};

/// The path below the base URL.
pub const PATH: &str = "/audio/transcriptions";

/// A provider that speaks OpenAI's file API.
pub struct OpenAiAudio {
    upstream: Upstream,
}

impl OpenAiAudio {
    /// A transcriber over `upstream`.
    #[must_use]
    pub fn new(upstream: Upstream) -> Self {
        Self { upstream }
    }

    /// The form of a call: the fields in the order the API lists them.
    #[must_use]
    pub fn form(request: &TranscribeRequest) -> (String, bytes::Bytes) {
        let (bytes, content_type, name) = request.audio.as_file();
        let mut form = FormWriter::new();
        form.file("file", name, &content_type, &bytes);
        form.text("model", &request.model);
        if let Some(language) = &request.language {
            form.text("language", language);
        }
        form.text(
            "response_format",
            if request.segments {
                "verbose_json"
            } else {
                "json"
            },
        );
        form.finish()
    }

    /// The transcript of a successful answer, or `None` when the body is not what the API answers.
    #[must_use]
    pub fn read(body: &[u8]) -> Option<Transcript> {
        let answer: Value = serde_json::from_slice(body).ok()?;
        Some(Transcript {
            text: clean(answer.get("text")?.as_str()?),
            language: answer
                .get("language")
                .and_then(Value::as_str)
                .filter(|l| !l.is_empty())
                .map(str::to_owned),
            segments: segments_of(&answer),
        })
    }
}

#[async_trait]
impl Transcriber for OpenAiAudio {
    fn id(&self) -> &str {
        self.upstream.id()
    }

    fn target(&self) -> &ProviderTarget {
        self.upstream.target()
    }

    async fn transcribe(&self, request: TranscribeRequest) -> Result<Transcript, TranscribeError> {
        let form = Self::form(&request);
        let reply = self.upstream.post_form(PATH, form, request.headers).await?;
        if reply.status >= 400 {
            return Err(refusal(reply.status, &reply.body));
        }
        Self::read(&reply.body).ok_or(TranscribeError::Provider(ProviderError::Interrupted))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcribe::{Audio, Segment};
    use bytes::Bytes;

    fn request(segments: bool, language: Option<&str>) -> TranscribeRequest {
        TranscribeRequest {
            audio: Audio::File {
                bytes: Bytes::from_static(b"RIFFxxxx"),
                content_type: "audio/wav".into(),
            },
            model: "whisper-1".into(),
            language: language.map(str::to_owned),
            segments,
            headers: Vec::new(),
        }
    }

    fn fields(form: &(String, Bytes)) -> Vec<(String, bool, String)> {
        crate::multipart::parse(&form.0, &form.1)
            .unwrap()
            .into_iter()
            .map(|p| {
                (
                    p.name,
                    p.is_file,
                    String::from_utf8_lossy(&p.data).into_owned(),
                )
            })
            .collect()
    }

    #[test]
    fn the_form_has_the_file_the_model_and_the_format_and_a_language_only_when_asked() {
        let plain = fields(&OpenAiAudio::form(&request(false, None)));
        assert_eq!(
            plain,
            [
                ("file".to_owned(), true, "RIFFxxxx".to_owned()),
                ("model".to_owned(), false, "whisper-1".to_owned()),
                ("response_format".to_owned(), false, "json".to_owned()),
            ]
        );
        let full = fields(&OpenAiAudio::form(&request(true, Some("fr"))));
        assert!(full.contains(&("language".to_owned(), false, "fr".to_owned())));
        assert!(full.contains(&(
            "response_format".to_owned(),
            false,
            "verbose_json".to_owned()
        )));
    }

    #[test]
    fn the_file_name_is_the_gateway_s_and_the_form_carries_nothing_else_of_the_caller() {
        let form = OpenAiAudio::form(&request(false, None));
        let text = String::from_utf8_lossy(&form.1).into_owned();
        assert!(text.contains("filename=\"audio.wav\""), "{text}");
        assert!(text.contains("Content-Type: audio/wav"));
        assert!(form.0.starts_with("multipart/form-data; boundary="));
    }

    #[test]
    fn a_json_answer_is_its_text_and_a_verbose_one_has_the_language_and_the_segments() {
        let json = OpenAiAudio::read(br#"{"text":"  Hello world. "}"#).unwrap();
        assert_eq!(json.text, "Hello world.");
        assert!(json.language.is_none() && json.segments.is_empty());
        let verbose = OpenAiAudio::read(
            br#"{"task":"transcribe","language":"english","duration":2.1,"text":"Hi there","segments":[{"id":0,"start":0.0,"end":2.1,"text":" Hi there","tokens":[1]}]}"#,
        )
        .unwrap();
        assert_eq!(verbose.language.as_deref(), Some("english"));
        assert_eq!(
            verbose.segments,
            vec![Segment {
                start: 0.0,
                end: 2.1,
                text: "Hi there".into()
            }]
        );
    }

    #[test]
    fn an_answer_that_is_not_a_transcript_is_unreadable() {
        assert!(OpenAiAudio::read(b"plain text").is_none());
        assert!(OpenAiAudio::read(br#"{"words":[]}"#).is_none());
        assert!(OpenAiAudio::read(br#"{"text":3}"#).is_none());
    }
}

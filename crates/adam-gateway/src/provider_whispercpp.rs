//! whisper.cpp's native server (`upstreamWire: whisper_cpp`): `POST {baseUrl}/inference`, a multipart form. The provider type
//! is [`WhisperCpp`], a [`crate::transcribe::Transcriber`]. A whisper.cpp server also has an OpenAI-compatible mode; that one is
//! `upstreamWire: openai_transcriptions`, and either may be used.
//!
//! What it relies on, each with where it was read:
//!
//! - `POST /inference` takes a multipart form with `file` (required), and optional `temperature`, `temperature_inc`, `prompt`,
//!   `carry_initial_prompt` and `response_format` (`json`, `verbose_json`, `text`, `srt`, `vtt`). *Verified 2026-12-06*, the server's
//!   README (`examples/server/README.md`, "POST /inference").
//! - `language` is a form field. `language=auto` makes the server detect the language and then decode, so with no hint from the
//!   caller the adapter sends `language=auto`. `detect_language=true` is not that: it makes the server stop after detecting the
//!   language and return no text (`--detect-language` is "exit after automatically detecting language", and
//!   `whisper_full_with_state` returns right after detection when `params.detect_language` is set), so the adapter never sends it.
//!   Without either the server decodes as English. *Verified 2026-12-07*, the server's source v1.7.6 (`examples/server/server.cpp`,
//!   the `language` and `detect_language` form fields; `src/whisper.cpp`, `whisper_full_with_state`), and a production call that
//!   returned empty text.
//! - The `json` text joins segments with a newline; the adapter turns each whitespace run that holds a newline into one space.
//! - The model is the one the server was started with (`-m`): the form has no `model` field, and the catalogue's `providerModel`
//!   only names it in the gateway's records. *Verified 2026-12-06*, the same README.
//! - The answer for `json` is `{"text": "..."}` (the text starts with a space and may end with a newline). For `verbose_json` it
//!   also has `language`, `duration` and `segments` with `id`, `text`, `start` and `end` in seconds. *Verified 2026-12-06*,
//!   `server.cpp` (the segment object). That `language` is a code (`en`) there is *unverified*.
//! - Without the server's `--convert` flag only WAV is read; with it, ffmpeg converts the rest. The gateway sends what the caller
//!   sent (WAV in this slice), at any sample rate, which the server resamples to 16 kHz. *Verified 2026-12-06*, `server.cpp` (the
//!   `ffmpeg_converter` branch).
//! - An error is `{"error": "..."}` with status 400 (audio unreadable) or 500 (ffmpeg failed). *Verified 2026-12-06*, `server.cpp`.
//!   It is read into OpenAI's error object.
//! - The server holds one model and runs one inference at a time: a call that waits is slow, not refused. *Unverified* for
//!   concurrent calls; the provider's `readTimeoutSecs` bounds the wait.

use async_trait::async_trait;
use serde_json::Value;

use crate::multipart::FormWriter;
use crate::provider::{ProviderError, ProviderTarget};
use crate::transcribe::{
    TranscribeError, TranscribeRequest, Transcriber, Transcript, Upstream, clean, refusal,
    segments_of,
};

/// The path below the base URL.
pub const PATH: &str = "/inference";

/// A whisper.cpp server.
pub struct WhisperCpp {
    upstream: Upstream,
}

impl WhisperCpp {
    /// A transcriber over `upstream`.
    #[must_use]
    pub fn new(upstream: Upstream) -> Self {
        Self { upstream }
    }

    /// The form of a call.
    #[must_use]
    pub fn form(request: &TranscribeRequest) -> (String, bytes::Bytes) {
        let (bytes, content_type, name) = request.audio.as_file();
        let mut form = FormWriter::new();
        form.file("file", name, &content_type, &bytes);
        form.text(
            "response_format",
            if request.segments {
                "verbose_json"
            } else {
                "json"
            },
        );
        match &request.language {
            Some(language) => form.text("language", language),
            None => form.text("language", "auto"),
        };
        form.finish()
    }

    /// The transcript of a successful answer, or `None` when the body is not what the server answers.
    #[must_use]
    pub fn read(body: &[u8]) -> Option<Transcript> {
        let answer: Value = serde_json::from_slice(body).ok()?;
        Some(Transcript {
            text: one_line(&clean(answer.get("text")?.as_str()?)),
            language: answer
                .get("language")
                .and_then(Value::as_str)
                .filter(|l| !l.is_empty())
                .map(str::to_owned),
            segments: segments_of(&answer),
        })
    }
}

/// Replace every run of whitespace that holds a newline with one space: the server's `json` text joins its segments with a
/// newline, where OpenAI's text has a space. Single spaces inside a segment stay as they are.
fn one_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run = String::new();
    for c in text.chars() {
        if c.is_whitespace() {
            run.push(c);
            continue;
        }
        flush(&mut out, &mut run);
        out.push(c);
    }
    flush(&mut out, &mut run);
    out
}

fn flush(out: &mut String, run: &mut String) {
    if run.contains('\n') {
        out.push(' ');
    } else {
        out.push_str(run);
    }
    run.clear();
}

#[async_trait]
impl Transcriber for WhisperCpp {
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

    fn request(language: Option<&str>, segments: bool) -> TranscribeRequest {
        TranscribeRequest {
            audio: Audio::Pcm16kMono(Bytes::from(vec![0_u8; 3200])),
            model: "ignored-by-the-server".into(),
            language: language.map(str::to_owned),
            segments,
            headers: Vec::new(),
        }
    }

    fn fields(form: &(String, Bytes)) -> Vec<(String, String)> {
        crate::multipart::parse(&form.0, &form.1)
            .unwrap()
            .into_iter()
            .map(|p| {
                let value = if p.is_file {
                    format!("<{} bytes>", p.data.len())
                } else {
                    String::from_utf8_lossy(&p.data).into_owned()
                };
                (p.name, value)
            })
            .collect()
    }

    #[test]
    fn the_form_has_the_file_the_format_and_a_language_or_auto_and_no_model_and_never_detect_language()
     {
        let hinted = fields(&WhisperCpp::form(&request(Some("fr"), false)));
        assert_eq!(
            hinted,
            [
                ("file".to_owned(), "<3244 bytes>".to_owned()),
                ("response_format".to_owned(), "json".to_owned()),
                ("language".to_owned(), "fr".to_owned()),
            ]
        );
        let open = fields(&WhisperCpp::form(&request(None, true)));
        // `language=auto` detects and transcribes; `detect_language` would stop the server after detection, with empty text.
        assert!(open.contains(&("language".to_owned(), "auto".to_owned())));
        assert!(open.contains(&("response_format".to_owned(), "verbose_json".to_owned())));
        assert!(
            !open
                .iter()
                .any(|(n, _)| n == "model" || n == "detect_language")
        );
    }

    #[test]
    fn segments_joined_by_a_newline_read_as_one_line_of_text() {
        // Seen in production with `language=en`: the server's `json` answer joined segments with a newline
        // (`"Hello from another.\n Hope you're fine."`), where OpenAI's text has a single space.
        let answer =
            WhisperCpp::read(br#"{"text":" Hello from another.\n Hope you're fine.\n"}"#).unwrap();
        assert_eq!(answer.text, "Hello from another. Hope you're fine.");
        let kept = WhisperCpp::read(br#"{"text":" Two  spaces stay.\r\n\n Next."}"#).unwrap();
        assert_eq!(kept.text, "Two  spaces stay. Next.");
    }

    #[test]
    fn the_answer_text_loses_the_leading_space_and_the_segments_keep_their_times() {
        let json = WhisperCpp::read(br#"{"text":" And so, my fellow Americans.\n"}"#).unwrap();
        assert_eq!(json.text, "And so, my fellow Americans.");
        let verbose = WhisperCpp::read(
            br#"{"task":"transcribe","language":"en","duration":11.0,"text":" Ask not.","segments":[{"id":0,"text":" Ask not.","start":0.0,"end":3.2,"temperature":0.0,"avg_logprob":-0.1,"no_speech_prob":0.01}]}"#,
        )
        .unwrap();
        assert_eq!(verbose.language.as_deref(), Some("en"));
        assert_eq!(
            verbose.segments,
            vec![Segment {
                start: 0.0,
                end: 3.2,
                text: "Ask not.".into()
            }]
        );
    }

    #[test]
    fn a_body_that_is_not_the_servers_answer_is_unreadable() {
        assert!(WhisperCpp::read(b"").is_none());
        assert!(WhisperCpp::read(br#"{"error":"x"}"#).is_none());
    }
}

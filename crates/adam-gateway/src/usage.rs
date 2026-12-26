//! The usage event and the port that takes it (ADR-0058). It states **facts only**: who, which model
//! on which provider, how many tokens of each kind, which API, how long. **It carries no cost**: the
//! OpenTelemetry Collector prices it for the usage pages, and adam-treasury prices the debit made from it ([`crate::debit`]) (`cost_nano`, integer nano-USD) from a price table, so a price
//! change is a collector change and the gateway never knows what a token is worth. The names are those
//! of the `usage_events` stream (`account_id`, `model`, `prompt_tokens`, ...), so another-usage and the
//! dashboards keep reading it.

use std::path::Path;

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::Mutex;

/// One metered model call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UsageEvent {
    /// Whether the platform charges for the call. Written to the record only when it does not (`"billing": "none"`), so a
    /// charged record is what it always was. The debit and the reconciler both read it ([`crate::debit::Batch::for_call`]).
    #[serde(
        skip_serializing_if = "is_priced",
        serialize_with = "serialize_billing"
    )]
    pub billing: crate::catalogue::Billing,
    /// The account the spend is booked to.
    pub account_id: String,
    /// The model the caller asked for (the catalogue id, not the provider's name).
    pub model: String,
    /// The client the person used, when the verifier named one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub azp: Option<String>,
    /// The thread the person's signed prompt named, on a signed agent's call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    /// The message the person's signed prompt named, on a signed agent's call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// The shared project the call was made in, when there is one: `account_id` is then the project's owner, who pays.
    #[serde(flatten)]
    pub project: Option<ProjectUse>,
    /// The gateway's own id for the call: the key a consumer makes the event once-only by.
    pub event_id: String,
    /// When the call was metered: the `occurredAt` of its debit (ADR-AG-0008). The debit takes it from here, so the usage
    /// record and the debit cannot disagree, and the reconciler sends the same instant again. Without it the record has
    /// only the log's own timestamp, which is taken later and is not the debit's.
    pub occurred_at: DateTime<Utc>,
    /// The front door the caller used: `responses` (`/v1/responses`), `messages` (`/anthropic/v1/messages`),
    /// `chat_completions_legacy` (the legacy `/openai/v1/chat/completions`), `transcription`
    /// (`/openai/v1/audio/transcriptions`) or `speech` (`/openai/v1/audio/speech`). The provider call behind each text door is the same, so it changes no count.
    pub operation: &'static str,
    /// The provider that served it (`providers[].id`).
    pub provider: String,
    /// Milliseconds from the request's arrival to the end of the answer.
    pub duration_ms: u64,
    /// Milliseconds to the first chunk of a streamed answer; absent for a whole answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_token_ms: Option<u64>,
    /// Input tokens (cached ones included).
    pub prompt_tokens: u64,
    /// Output tokens (reasoning ones included).
    pub completion_tokens: u64,
    /// Input plus output.
    pub total_tokens: u64,
    /// Input tokens served from the provider's cache.
    pub cached_tokens: u64,
    /// Input tokens the provider wrote to its cache on this call (part of `prompt_tokens`, which it prices
    /// apart: a cache write costs more than plain input). Absent from the record when zero, as the collector's
    /// defaulting statement reads a missing count as zero.
    #[serde(skip_serializing_if = "is_zero")]
    pub cache_write_tokens: u64,
    /// Output tokens spent on reasoning. `None` when the provider did not report it: the field
    /// is then absent from the record, in the OpenTelemetry sink and the JSON-lines sink alike (unknown, not zero).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    /// The trace and span ids of the call (hex), to join the record to its trace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace: Option<(String, String)>,
    /// A transcription's audio length in milliseconds, as the gateway measured it. Absent from every other record. No audio
    /// and no text is in the record: these two counts are all it says of the content.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_ms: Option<u64>,
    /// The seconds a transcription is debited: `audio_ms` rounded up to a whole second, at least one (meter `audio.seconds`).
    /// Absent from every other record.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billed_seconds: Option<u64>,
    /// A live dictation session's audio resent upstream, in milliseconds: each partial sends the open segment again, so it is
    /// more than `audio_ms`. Present on the record of a session only, which is how the debit and the reconciler tell it from a
    /// file (a session's debit is one `audio.seconds` event for each block of 60 seconds, [`crate::debit::audio_blocks`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_audio_ms: Option<u64>,
    /// How many segments a session closed (a count; no text).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub segments: Option<u64>,
    /// Milliseconds from the start of a session to its first `partial`, when it sent one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_partial_ms: Option<u64>,
    /// A speech call's input length in Unicode scalar values (`input.chars().count()`), which is the quantity of the
    /// `tts.characters` meter. Present on the record of a text-to-speech call only. No text is in the record.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_chars: Option<u64>,
    /// The bytes of audio a speech call returned. A count; no audio.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_bytes: Option<u64>,
    /// The voice of a speech call, an identifier (`[A-Za-z0-9_.-]`, at most 64) that the door has checked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice: Option<String>,
}

/// The project part of a usage record ([`crate::project`]). It never says in which chat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProjectUse {
    /// The project: the budget the debit is spent on.
    pub project_id: String,
    /// The person who sent the message.
    pub member_id: String,
    /// The currency of the project's budget.
    pub currency: String,
}

impl UsageEvent {
    /// Whether this is the record of a live dictation session, whose debit goes block by block while it runs.
    #[must_use]
    pub fn is_stream(&self) -> bool {
        self.upstream_audio_ms.is_some()
    }
}

fn is_priced(billing: &crate::catalogue::Billing) -> bool {
    *billing == crate::catalogue::Billing::Priced
}

fn serialize_billing<S: serde::Serializer>(
    billing: &crate::catalogue::Billing,
    s: S,
) -> Result<S::Ok, S::Error> {
    s.serialize_str(billing.record_word().unwrap_or("priced"))
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// A sink could not take an event. Names no value.
#[derive(Debug, thiserror::Error)]
pub enum UsageError {
    /// The destination could not be written.
    #[error("the usage sink could not be written")]
    Unavailable,
}

/// The usage port. `record` must be safe to call again with the same `event_id` (a consumer
/// makes events once-only by that id), and must not block the caller for long: the gateway calls it
/// from a task of its own, after the answer.
#[async_trait]
pub trait UsageSink: Send + Sync {
    /// Take one event.
    ///
    /// # Errors
    /// [`UsageError::Unavailable`] when it could not be kept.
    async fn record(&self, event: UsageEvent) -> Result<(), UsageError>;

    /// Whether this sink debits what it records: the debit's meters are then `<event_id>:<meter>`, so a front door may
    /// tell the caller the `event_id` as the call's `billing_id`. A sink that only logs says no, and so does the default.
    fn debits(&self) -> bool {
        false
    }

    /// Debit one block of a live dictation session's audio, now, while the session runs ([`crate::debit::AudioBlock`]). The
    /// session's own usage record comes later, through [`UsageSink::record`], and does not debit these seconds again. A sink
    /// that does not debit ignores it, and so does the default.
    fn debit_block(&self, _event: &UsageEvent, _block: crate::debit::AudioBlock) {}
}

/// The first adapter: one JSON object per line, appended to a file a collector tails (the
/// OpenTelemetry `filelog` receiver) and ships to OpenObserve and adam-treasury as it does today.
#[derive(Debug)]
pub struct JsonLinesSink {
    file: Mutex<tokio::fs::File>,
}

impl JsonLinesSink {
    /// Open (and create) `path` for appending.
    ///
    /// # Errors
    /// When the file cannot be opened: the start stops, not the first call.
    pub async fn open(path: &Path) -> std::io::Result<Self> {
        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .await?;
        Ok(Self {
            file: Mutex::new(file),
        })
    }
}

#[async_trait]
impl UsageSink for JsonLinesSink {
    async fn record(&self, event: UsageEvent) -> Result<(), UsageError> {
        let mut line = serde_json::to_vec(&event).map_err(|_| UsageError::Unavailable)?;
        line.push(b'\n');
        // One `write_all` of a whole line on an `O_APPEND` file: lines of concurrent calls never interleave.
        let mut file = self.file.lock().await;
        file.write_all(&line)
            .await
            .map_err(|_| UsageError::Unavailable)?;
        file.flush().await.map_err(|_| UsageError::Unavailable)
    }
}

/// The adapter for production: the event as an OpenTelemetry **log record** through the service's
/// shared OTLP pipeline (`adam_service::telemetry`), so the collector that carries the other signals
/// carries this one. The record's attributes are the event's fields, under the names the `usage_events` stream
/// already has (`account_id`, `model`, `prompt_tokens`, ...), plus the GenAI names
/// (`gen_ai.operation.name`, `gen_ai.request.model`, `gen_ai.usage.*`), and the record carries the
/// call's trace and span ids. It has no body: the event is its attributes.
pub struct OtelLogSink {
    logger: opentelemetry_sdk::logs::SdkLogger,
}

impl OtelLogSink {
    /// A sink over the telemetry's logger.
    #[must_use]
    pub fn new(telemetry: &crate::telemetry::Telemetry) -> Self {
        Self {
            logger: telemetry.logger().clone(),
        }
    }
}

/// The attribute that carries the debit's `occurredAt` (ADR-AG-0008). Records written before it existed lack it.
pub const OCCURRED_AT_ATTRIBUTE: &str = "occurred_at";

/// The event name of the record.
pub const USAGE_EVENT_NAME: &str = "another.llm_gateway.usage";

#[async_trait]
impl UsageSink for OtelLogSink {
    async fn record(&self, event: UsageEvent) -> Result<(), UsageError> {
        use opentelemetry::logs::{AnyValue, LogRecord as _, Logger as _, Severity};
        use opentelemetry::{
            Key,
            trace::{SpanId, TraceId},
        };

        let int = |value: u64| AnyValue::Int(i64::try_from(value).unwrap_or(i64::MAX));
        let mut record = self.logger.create_log_record();
        record.set_event_name(USAGE_EVENT_NAME);
        record.set_severity_number(Severity::Info);
        record.set_severity_text("INFO");
        let mut attributes: Vec<(Key, AnyValue)> = vec![
            ("account_id".into(), event.account_id.into()),
            ("model".into(), event.model.clone().into()),
            ("event_id".into(), event.event_id.into()),
            // ADR-AG-0008: the debit's `occurredAt`, to the nanosecond, so the reconciler sends the very same instant.
            (
                OCCURRED_AT_ATTRIBUTE.into(),
                event
                    .occurred_at
                    .to_rfc3339_opts(SecondsFormat::Nanos, true)
                    .into(),
            ),
            ("operation".into(), event.operation.into()),
            ("provider".into(), event.provider.into()),
            ("duration_ms".into(), int(event.duration_ms)),
            ("prompt_tokens".into(), int(event.prompt_tokens)),
            ("completion_tokens".into(), int(event.completion_tokens)),
            ("total_tokens".into(), int(event.total_tokens)),
            ("cached_tokens".into(), int(event.cached_tokens)),
            ("gen_ai.operation.name".into(), event.operation.into()),
            ("gen_ai.request.model".into(), event.model.into()),
            ("gen_ai.usage.input_tokens".into(), int(event.prompt_tokens)),
            (
                "gen_ai.usage.output_tokens".into(),
                int(event.completion_tokens),
            ),
        ];
        if let Some(word) = event.billing.record_word() {
            attributes.push(("billing".into(), word.into()));
        }
        if let Some(reasoning) = event.reasoning_tokens {
            attributes.push(("reasoning_tokens".into(), int(reasoning)));
        }
        if event.cache_write_tokens > 0 {
            attributes.push(("cache_write_tokens".into(), int(event.cache_write_tokens)));
            attributes.push((
                "gen_ai.usage.cache_creation.input_tokens".into(),
                int(event.cache_write_tokens),
            ));
        }
        if let Some(first) = event.first_token_ms {
            attributes.push(("first_token_ms".into(), int(first)));
        }
        if let Some(audio_ms) = event.audio_ms {
            attributes.push(("audio_ms".into(), int(audio_ms)));
        }
        if let Some(seconds) = event.billed_seconds {
            attributes.push(("billed_seconds".into(), int(seconds)));
        }
        if let Some(upstream) = event.upstream_audio_ms {
            attributes.push(("upstream_audio_ms".into(), int(upstream)));
        }
        if let Some(segments) = event.segments {
            attributes.push(("segments".into(), int(segments)));
        }
        if let Some(first) = event.first_partial_ms {
            attributes.push(("first_partial_ms".into(), int(first)));
        }
        if let Some(chars) = event.input_chars {
            attributes.push(("input_chars".into(), int(chars)));
        }
        if let Some(bytes) = event.audio_bytes {
            attributes.push(("audio_bytes".into(), int(bytes)));
        }
        if let Some(voice) = event.voice {
            attributes.push(("voice".into(), voice.into()));
        }
        if let Some(project) = event.project {
            attributes.push(("project_id".into(), project.project_id.into()));
            attributes.push(("member_id".into(), project.member_id.into()));
            attributes.push(("currency".into(), project.currency.into()));
        }
        if let Some(azp) = event.azp {
            attributes.push(("azp".into(), azp.into()));
        }
        if let Some(thread) = event.thread_id {
            attributes.push(("thread_id".into(), thread.into()));
        }
        if let Some(message) = event.message_id {
            attributes.push(("message_id".into(), message.into()));
        }
        record.add_attributes(attributes);
        if let Some((trace, span)) = &event.trace
            && let (Ok(trace), Ok(span)) = (TraceId::from_hex(trace), SpanId::from_hex(span))
        {
            record.set_trace_context(trace, span, None);
        }
        self.logger.emit(record);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(reasoning_tokens: Option<u64>) -> UsageEvent {
        UsageEvent {
            billing: crate::catalogue::Billing::Priced,
            account_id: "a".into(),
            model: "m".into(),
            azp: None,
            thread_id: None,
            message_id: None,
            project: None,
            event_id: "e".into(),
            occurred_at: Utc::now(),
            operation: "responses",
            provider: "p".into(),
            duration_ms: 1,
            first_token_ms: None,
            prompt_tokens: 1,
            completion_tokens: 64,
            total_tokens: 65,
            cached_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens,
            trace: None,
            audio_ms: None,
            billed_seconds: None,
            upstream_audio_ms: None,
            segments: None,
            first_partial_ms: None,
            input_chars: None,
            audio_bytes: None,
            voice: None,
        }
    }

    #[test]
    fn an_unknown_reasoning_count_is_absent_from_the_json_line_not_null_and_not_zero() {
        let unknown = serde_json::to_value(event(None)).expect("json");
        assert!(unknown.get("reasoning_tokens").is_none());
        let known = serde_json::to_value(event(Some(0))).expect("json");
        assert_eq!(known["reasoning_tokens"], 0);
    }
}

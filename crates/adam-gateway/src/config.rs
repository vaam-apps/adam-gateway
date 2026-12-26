//! Process configuration (ADR-0053): one YAML file, `--config`; no environment variable is read.
//! Every secret is a reference to a mounted file, resolved once at start; the file never holds a value.
//!
//! ```yaml
//! listen: { port: 3010, basePath: /llm }  # basePath defaults to `/`
//! surfaces: { openai: { basePath: /openai/v1 }, anthropic: { basePath: /anthropic/v1 }, speech: { basePath: /speech/v1 } }  # the defaults
//! identity:
//!   mode: edge
//!   accountHeader: x-account-id
//!   signedAgents:                       # off when absent: a cloud agent's signed calls, checked here
//!     audience: gateway                 # what another-signer signs for
//!     seal: { publicKeysHex: ["c22b..."] }        # the identity provider's seal keys, as the edge's file
//!     redis: { url: { file: /secrets/edge-redis/url }, keyPrefix: "edge:" }   # the edge's Redis
//!     prompt: { audience: "https://api.example.invalid", maxAgeSecs: 86400 }   # the person's signed prompt pays
//! budget:
//!   mode: enforce
//!   treasury: { url: http://adam-treasury.billing.svc.cluster.local:8080 }
//!   maxInFlight: 4                     # a person's metered calls at once (ADR-AG-0004), counted in limits.redis
//! limits:                              # off when absent: no model is limited
//!   windowSecs: 60                     # a fixed window, default 60
//!   redis: { url: { file: /secrets/limits-redis/url } }   # shared by every replica; fails closed
//!   default: { perAccount: 30 }        # for a model that names none
//!   models: { example-model: { perAccount: 60, total: 600 } }
//! responses:                           # off when absent: the stateful endpoints answer 501 (ADR-AG-0001)
//!   store: { redis: { url: { file: /secrets/responses-redis/url } } }   # or `memory: {}` for one local process
//!   retention: 30d                     # the TTL of every key (default 30d)
//!   background: { maxRunning: 64, staleAfter: 30s, maxEvents: 5000, drainOnStop: 5s }   # the defaults
//! usage: { sink: otel }
//! telemetry:
//!   otlpEndpoint: http://otel-collector:4318
//!   otlpHeaders: [{ name: authorization, value: { file: /secrets/otel/authorization } }]
//! providers:
//!   - id: deepinfra
//!     baseUrl: https://api.deepinfra.com/v1/openai
//!     wires: [responses]
//!     apiKey: { file: /secrets/deepinfra/apiKey }
//! models:
//!   - id: example-model
//!     provider: deepinfra
//!     providerModel: example-org/example-model
//!     ...
//!   - id: example-shared-model         # served by several providers, each its share of the calls
//!     upstreams:                       # instead of provider and providerModel; the weights sum to 100
//!       - { provider: deepinfra, providerModel: example-org/example-model, weight: 70 }
//!       - { provider: other, providerModel: example-model, weight: 30 }
//!     ...
//! ```
//!
//! There is no API key, no JWT and no JWKS setting here, on purpose: the gateway checks no token (ADR-0058). The one
//! credential it checks itself is a cloud agent's request signature (`identity.signedAgents`). `deny_unknown_fields` refuses one if somebody adds it. adam-treasury needs no credential either: it runs in
//! its headers mode and the gateway forwards the caller's edge identity (`budget.treasury`). There is no price
//! or currency setting, other than a model's *display* price: the gateway does not price calls, and adam-treasury chooses
//! the currency of a balance check.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use adam_service::base_path::BasePath;
use adam_service::catalog::{Catalog, CatalogSection};
use adam_service::config::file::{
    FileError, Loaded, ProcessResolver, Rules, SecretRef, SecretString, Secrets,
};
use adam_service::config::startup::TelemetrySettings;
use axum::http::HeaderName;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::anthropic::{AnthropicSettings, Auth, Thinking};
use crate::api::Surfaces;
use crate::budget::BudgetMode;
use crate::catalogue::{
    CountTokenizer, DisplayPrice, ModelEntry, ModelExtras, ModelKind, REASONING_EFFORTS, Reasoning,
    RequestLimits, Upstream,
};
use crate::chat::{ChatFlavour, MaxTokensParam, ReasoningParam};
use crate::gemini::{GeminiSettings, GeminiThinking};
use crate::image_convert::{ImageFormats, ImageKind, accepted_by};
use crate::input_files::{FilesMode, ProviderFiles};
use crate::provider::{ResponsesEndpoint, TransportMode, UpstreamWire};
use crate::provider_bedrock::{BEDROCK_VERSION, BedrockSettings, is_region};
use crate::wire::Wire;

/// The default port.
pub const DEFAULT_PORT: u16 = 3010;
/// A listed price above this (nano-USD per million tokens: USD 100 per million) is a typo. It is also the
/// bound the collector's integer arithmetic is designed for (ADR-0058, "The collector prices").
const MAX_PRICE: u64 = 100_000_000_000;

/// The file.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct FileConfig {
    /// Where to bind.
    #[serde(default)]
    pub listen: ListenSection,
    /// Where the caller's identity comes from.
    #[serde(default)]
    pub identity: IdentitySection,
    /// The balance check.
    #[serde(default)]
    pub budget: BudgetSection,
    /// The rate limit of each model, per account and in total (off when absent).
    pub limits: Option<LimitsSection>,
    /// Where usage events go.
    #[serde(default)]
    pub usage: UsageSection,
    /// Logs, spans, metrics and the usage record: `adam_service`'s telemetry, as the other services.
    #[serde(default)]
    pub telemetry: TelemetryFileSection,
    /// The model providers.
    pub providers: Vec<ProviderSection>,
    /// The catalogue.
    pub models: Vec<ModelSection>,
    /// What `/.well-known/api-catalog` publishes (ADR-0070). Not the model catalogue above.
    pub catalog: CatalogSection,
    /// Where each provider-compatible surface is served, under `listen.basePath`.
    #[serde(default)]
    pub surfaces: SurfacesSection,
    /// The Responses API's own settings: the state it keeps (off when it names no store) and the WebSocket mode.
    #[serde(default)]
    pub responses: ResponsesSection,
    /// The debit reconciler, `adam-gateway reconcile` (ADR-AG-0008). Only that subcommand reads it; the serving process
    /// ignores it.
    pub reconcile: Option<ReconcileSection>,
    /// Where a person's files are read from (ADR-AG-0009, amended by the owner's row 667). Absent: the gateway reads no
    /// file by id.
    pub files: Option<FilesSection>,
    /// The limits of the speech doors (`POST {openai}/audio/transcriptions` and `POST {openai}/audio/speech`). Each door is on
    /// when a model of its kind (`transcription`, `speech`) is in the catalogue.
    #[serde(default)]
    pub speech: SpeechSection,
    /// A person's own model keys (ADR 0137). Off when absent.
    pub own_keys: Option<crate::own_keys::config::OwnKeysSection>,
    /// Shared projects, paid by their owner (ADR-AG-0013, proposed). Off when absent.
    pub projects: Option<crate::project::config::ProjectsSection>,
}

/// `speech`: what the speech doors accept.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SpeechSection {
    /// The limits of `POST {openai}/audio/transcriptions`.
    #[serde(default)]
    pub transcription: TranscriptionSection,
    /// The limits of `POST {openai}/audio/speech`.
    #[serde(default)]
    pub synthesis: SynthesisSection,
    /// The live dictation session, `GET {speech}/stream`.
    #[serde(default)]
    pub stream: StreamSection,
}

/// `speech.stream`: the live dictation session's limits and timings. Every key has a default.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct StreamSection {
    /// The longest session, in seconds of audio (default 120, 1 to 3600). After it the client gets `error time_limit`, once
    /// the finals owed are sent.
    pub max_session_seconds: Option<u64>,
    /// The socket closes after this many seconds with no audio (default 30, 1 to 600).
    pub idle_seconds: Option<u64>,
    /// How many sessions one person may have open at once on a replica (default 2, 1 to 100). One more is a 429
    /// `too_many_sessions` at the upgrade.
    pub max_sessions_per_person: Option<u64>,
    /// Quiet that closes a segment, in milliseconds (default 600, 100 to 10000).
    pub silence_ms: Option<u64>,
    /// The longest segment, in milliseconds (default 15000, 1000 to 30000).
    pub max_segment_ms: Option<u64>,
    /// How much new audio in the open segment makes the next `partial`, in milliseconds (default 1000, 200 to 10000).
    pub partial_interval_ms: Option<u64>,
    /// A 20 ms window whose RMS is under this, on the 16-bit sample scale, is quiet (default 400, 1 to 10000).
    pub silence_rms: Option<u32>,
    /// The largest frame, in bytes (default 65536, 1024 to 1048576).
    pub max_frame_bytes: Option<u64>,
    /// The model of a `start` that names none (a catalogue id of `kind: transcription`). Without it, the catalogue's only
    /// transcription model.
    pub default_model: Option<String>,
}

/// `speech.transcription`.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct TranscriptionSection {
    /// The longest audio one request may carry, in seconds (default 120, at most 7200). Longer is refused with a 413
    /// `audio_too_long`, before the balance check and the upstream.
    pub max_seconds: Option<u64>,
    /// The largest request body, in bytes (default 26214400, 25 MiB, the limit of OpenAI's own file API; at most 268435456).
    /// A larger body is refused with a 413 before it is read.
    pub max_body_bytes: Option<u64>,
}

/// `speech.synthesis`.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SynthesisSection {
    /// The longest `input` one request may carry, in characters (Unicode scalar values; default 4096, the limit of OpenAI's own
    /// speech API; 1 to 100000). Longer is refused with a 400 `input_too_long`, before the balance check and the upstream.
    pub max_input_chars: Option<u64>,
    /// The most audio one answer may carry, in bytes (default 33554432, 32 MiB; 1 to 268435456). An upstream that sends more is
    /// cut off and the call is not billed.
    pub max_audio_bytes: Option<u64>,
    /// The longest a call may take from the request to the last byte of audio, in seconds (default 120, 1 to 900). An upstream
    /// that takes longer is a 504 `provider_timeout` before the first byte, and a cut answer, not billed, after it.
    pub timeout_seconds: Option<u64>,
}

impl StreamSection {
    /// The settings, with the defaults where the file is silent. Run the rules first.
    fn settings(&self) -> crate::speech_stream::StreamSettings {
        let d = crate::speech_stream::StreamSettings::default();
        crate::speech_stream::StreamSettings {
            max_session_secs: self.max_session_seconds.unwrap_or(d.max_session_secs),
            idle_secs: self.idle_seconds.unwrap_or(d.idle_secs),
            max_sessions: self
                .max_sessions_per_person
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(d.max_sessions),
            silence_ms: self.silence_ms.unwrap_or(d.silence_ms),
            max_segment_ms: self.max_segment_ms.unwrap_or(d.max_segment_ms),
            partial_interval_ms: self.partial_interval_ms.unwrap_or(d.partial_interval_ms),
            silence_rms: self.silence_rms.unwrap_or(d.silence_rms),
            max_frame_bytes: self
                .max_frame_bytes
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(d.max_frame_bytes),
            default_model: self.default_model.clone(),
        }
    }
}

impl SynthesisSection {
    /// The settings, with the defaults where the file is silent. Run the rules first.
    fn settings(&self) -> crate::synthesis::SynthesisSettings {
        let d = crate::synthesis::SynthesisSettings::default();
        crate::synthesis::SynthesisSettings {
            max_input_chars: self
                .max_input_chars
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(d.max_input_chars),
            max_audio_bytes: self
                .max_audio_bytes
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(d.max_audio_bytes),
            timeout: self
                .timeout_seconds
                .map_or(d.timeout, std::time::Duration::from_secs),
        }
    }
}

/// The rules of `speech.stream`.
fn stream_rules(section: &StreamSection, errors: &mut Vec<FileError>) {
    let mut range = |key: &str, value: Option<u64>, low: u64, high: u64| {
        if let Some(value) = value
            && !(low..=high).contains(&value)
        {
            errors.push(FileError::rule(
                format!("speech.stream.{key}"),
                format!("expected {low} to {high}"),
            ));
        }
    };
    range("maxSessionSeconds", section.max_session_seconds, 1, 3600);
    range("idleSeconds", section.idle_seconds, 1, 600);
    range(
        "maxSessionsPerPerson",
        section.max_sessions_per_person,
        1,
        100,
    );
    range("silenceMs", section.silence_ms, 100, 10_000);
    range("maxSegmentMs", section.max_segment_ms, 1000, 30_000);
    range(
        "partialIntervalMs",
        section.partial_interval_ms,
        200,
        10_000,
    );
    range("silenceRms", section.silence_rms.map(u64::from), 1, 10_000);
    range("maxFrameBytes", section.max_frame_bytes, 1024, 1 << 20);
    if let (Some(silence), Some(longest)) = (section.silence_ms, section.max_segment_ms)
        && silence >= longest
    {
        errors.push(FileError::rule(
            "speech.stream.silenceMs",
            "must be under `speech.stream.maxSegmentMs`",
        ));
    }
}

/// The largest `speech.transcription.maxSeconds`.
const MAX_TRANSCRIPTION_SECONDS: u64 = 7200;
/// The largest `speech.transcription.maxBodyBytes`.
const MAX_TRANSCRIPTION_BODY: u64 = 256 << 20;
/// The largest `speech.synthesis.maxInputChars`.
const MAX_SYNTHESIS_CHARS: u64 = 100_000;
/// The largest `speech.synthesis.maxAudioBytes`.
const MAX_SYNTHESIS_AUDIO: u64 = 256 << 20;
/// The largest `speech.synthesis.timeoutSeconds`.
const MAX_SYNTHESIS_TIMEOUT: u64 = 900;

/// `files` (ADR-AG-0009): the gateway reads a person's file by its `file_id`, for the caller's account only.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct FilesSection {
    /// The store the files are in. Read only: the gateway's client has no call that writes or deletes.
    pub store: FilesStoreSection,
}

/// `files.store`: one kind of store.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct FilesStoreSection {
    /// An S3-compatible bucket: the one the orchestrator writes a person's files to.
    pub s3: FilesS3Section,
}

/// `files.store.s3`: the bucket and the credential that reads it. The object of `file-<thread>-<sha256>` of the caller's
/// account is `<prefix><hex(sha256(account))>/<thread>/<sha256>`.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct FilesS3Section {
    /// The S3-compatible endpoint's URL, such as `https://s3.example.com`. Absent: `https://s3.{region}.amazonaws.com`.
    pub endpoint: Option<String>,
    /// The signing region (default `us-east-1`).
    pub region: Option<String>,
    /// The bucket.
    pub bucket: String,
    /// The key prefix before the account's segment (default `files/`).
    pub prefix: Option<String>,
    /// `true` (default): `{endpoint}/{bucket}/{key}`, which S3-compatible stores take. `false`: `{bucket}.{host}`.
    pub path_style: Option<bool>,
    /// The access key id: `{ file: PATH }` or `{ env: NAME }`. The client only reads with it.
    pub access_key_id: SecretRef,
    /// The secret access key: `{ file: PATH }` or `{ env: NAME }`.
    pub secret_access_key: SecretRef,
    /// The longest one request to the store may take, in seconds (1 to 600, default 30).
    pub timeout_secs: Option<u64>,
}

/// The rules of `files`.
fn files_rules(file: &FileConfig, errors: &mut Vec<FileError>) {
    let Some(section) = &file.files else {
        return;
    };
    let s3 = &section.store.s3;
    if let Some(endpoint) = &s3.endpoint
        && !(endpoint.starts_with("https://") || endpoint.starts_with("http://"))
    {
        errors.push(FileError::rule(
            "files.store.s3.endpoint",
            "expected a URL that starts with https:// (or http:// for a local store)",
        ));
    }
    let bucket_ok = !s3.bucket.is_empty()
        && s3.bucket.len() <= 255
        && s3
            .bucket
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.' || b == b'_');
    if !bucket_ok {
        errors.push(FileError::rule(
            "files.store.s3.bucket",
            "expected a bucket name of letters, digits and `- . _`",
        ));
    }
    if let Some(prefix) = &s3.prefix
        && (prefix.contains("//") || prefix.contains("..") || prefix.contains('\\'))
    {
        errors.push(FileError::rule(
            "files.store.s3.prefix",
            "expected a key prefix such as `files/`, with no `//`, `..` or backslash",
        ));
    }
    if !s3.timeout_secs.is_none_or(|t| (1..=600).contains(&t)) {
        errors.push(FileError::rule(
            "files.store.s3.timeoutSecs",
            "expected a whole number of seconds between 1 and 600",
        ));
    }
}

/// `reconcile` (ADR-AG-0008): the settings of `adam-gateway reconcile`, a daily job that resends the debit of each usage
/// record in a window to adam-treasury and reports what adam-treasury had not recorded. It needs `budget.treasury` with
/// the debit on, and reads no provider key.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ReconcileSection {
    /// How many days back the window reaches (1 to 90, default 3). It must be below `intakeWindowDays`.
    pub lookback_days: Option<u64>,
    /// Records younger than this many minutes are left to the live debit (default 120). It must be below the look-back.
    pub settle_minutes: Option<u64>,
    /// The age, in days, past which adam-treasury no longer takes a usage event in (1 to 365, default 7): its own intake
    /// window, set here to match. The reconciler sends events up to `lookbackDays` old, so it refuses to start when
    /// `lookbackDays` is at or above this.
    pub intake_window_days: Option<u64>,
    /// The collector's archive, read-only.
    pub s3: ReconcileS3Section,
}

/// `reconcile.s3`: where the collector's `awss3` exporter writes, and the credential that reads it. The reconciler never
/// writes or deletes.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ReconcileS3Section {
    /// The S3-compatible endpoint's URL, such as `https://s3.example.com`. Absent: `https://s3.{region}.amazonaws.com`.
    pub endpoint: Option<String>,
    /// The signing region (default `us-east-1`, the exporter's own default).
    pub region: Option<String>,
    /// The bucket.
    pub bucket: String,
    /// The key prefix before the partition: the exporter's `s3_base_prefix` and `s3_prefix` joined with `/` (default none).
    pub prefix: Option<String>,
    /// The exporter's `s3_partition_format`, strftime (default `year=%Y/month=%m/day=%d/hour=%H`). Its leading
    /// directories that name a date are what the reconciler lists by.
    pub partition_format: Option<String>,
    /// The exporter's `s3_partition_timezone`: `UTC` (default) or a fixed offset such as `+01:00`. Set the collector's to
    /// `UTC`: a named zone moves with its clock changes.
    pub partition_timezone: Option<String>,
    /// The exporter's `file_prefix` (default none): the logs objects are named `{filePrefix}logs_{id}.json.gz`.
    pub file_prefix: Option<String>,
    /// `true` (default): `{endpoint}/{bucket}/{key}`, which S3-compatible stores take. `false`: `{bucket}.{host}`.
    pub path_style: Option<bool>,
    /// The read-only access key id: `{ file: PATH }` or `{ env: NAME }`.
    pub access_key_id: SecretRef,
    /// The read-only secret access key: `{ file: PATH }` or `{ env: NAME }`.
    pub secret_access_key: SecretRef,
    /// The longest one request to the store may take, in seconds (1 to 600, default 60).
    pub timeout_secs: Option<u64>,
}

/// The rules of `reconcile`.
fn reconcile_rules(file: &FileConfig, errors: &mut Vec<FileError>) {
    let Some(section) = &file.reconcile else {
        return;
    };
    let lookback = section
        .lookback_days
        .unwrap_or(crate::reconcile::DEFAULT_LOOKBACK_DAYS);
    let settle = section
        .settle_minutes
        .unwrap_or(crate::reconcile::DEFAULT_SETTLE_MINUTES);
    let intake = section
        .intake_window_days
        .unwrap_or(crate::reconcile::DEFAULT_INTAKE_WINDOW_DAYS);
    if !(1..=90).contains(&lookback) {
        errors.push(FileError::rule(
            "reconcile.lookbackDays",
            "expected a whole number of days between 1 and 90",
        ));
    }
    if !(1..=365).contains(&intake) {
        errors.push(FileError::rule(
            "reconcile.intakeWindowDays",
            "expected a whole number of days between 1 and 365",
        ));
    }
    if (1..=90).contains(&lookback) && (1..=365).contains(&intake) {
        match crate::reconcile::check_bounds(lookback, settle, intake) {
            Ok(()) => {}
            Err(crate::reconcile::ReconcileError::LookbackNotBelowIntake { .. }) => {
                errors.push(FileError::rule(
                    "reconcile.lookbackDays",
                    format!(
                        "{lookback} is at or above reconcile.intakeWindowDays ({intake}): adam-treasury no longer takes an event that old; lower it, or set the intake window to adam-treasury's"
                    ),
                ));
            }
            Err(crate::reconcile::ReconcileError::EmptyWindow { .. }) => {
                errors.push(FileError::rule(
                    "reconcile.settleMinutes",
                    "must be below reconcile.lookbackDays in minutes: the window would be empty",
                ));
            }
        }
    }
    let s3 = &section.s3;
    if let Some(endpoint) = &s3.endpoint
        && !(endpoint.starts_with("https://") || endpoint.starts_with("http://"))
    {
        errors.push(FileError::rule(
            "reconcile.s3.endpoint",
            "expected a URL that starts with https:// (or http:// for a local store)",
        ));
    }
    let bucket_ok = !s3.bucket.is_empty()
        && s3.bucket.len() <= 255
        && s3
            .bucket
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.' || b == b'_');
    if !bucket_ok {
        errors.push(FileError::rule(
            "reconcile.s3.bucket",
            "expected a bucket name of letters, digits and `- . _`",
        ));
    }
    if let Some(format) = &s3.partition_format
        && let Err(reason) = crate::reconcile::Partition::check_format(format)
    {
        errors.push(FileError::rule("reconcile.s3.partitionFormat", reason));
    }
    if let Some(zone) = &s3.partition_timezone
        && let Err(reason) = crate::reconcile::Partition::parse_offset(zone)
    {
        errors.push(FileError::rule(
            "reconcile.s3.partitionTimezone",
            format!("expected {reason}"),
        ));
    }
    if !s3.timeout_secs.is_none_or(|t| (1..=600).contains(&t)) {
        errors.push(FileError::rule(
            "reconcile.s3.timeoutSecs",
            "expected a whole number of seconds between 1 and 600",
        ));
    }
}

/// `responses.background`: how a replica runs `background: true` responses (ADR-AG-0001, decisions 7 and 8).
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BackgroundSection {
    /// The most background responses one replica runs at once, 1 to 10000 (default 64). A create above it answers 429
    /// `background_capacity`.
    pub max_running: Option<usize>,
    /// A background response whose task has not been heard from for this long reads as `failed`. A whole number and a unit
    /// (`ms`, `s`, `m`, `h`), from 3s to 1h (default `30s`).
    pub stale_after: Option<String>,
    /// The most events one response keeps in its event log, 10 to 1000000 (default 5000). Past it only the deltas are
    /// dropped: up to 1000 other events (each item's `added` and `done`) and the terminal one are kept on top of them.
    pub max_events: Option<usize>,
    /// On a stop, how long the running background responses get to end before they are stopped and written `failed`. A
    /// whole number and a unit (`ms`, `s`, `m`, `h`), from 0s to 10m (default `5s`). With `budget.debit.flushSecs`, it
    /// has to fit in the pod's termination grace period.
    pub drain_on_stop: Option<String>,
}

impl BackgroundSection {
    /// The rules, under `responses.background`.
    fn rules(&self) -> Vec<FileError> {
        let mut errors = Vec::new();
        if let Some(n) = self.max_running
            && !(1..=10_000).contains(&n)
        {
            errors.push(FileError::rule(
                "responses.background.maxRunning",
                "expected a whole number from 1 to 10000",
            ));
        }
        if let Some(text) = &self.stale_after {
            let in_range = parse_duration(text)
                .is_some_and(|d| d >= Duration::from_secs(3) && d <= Duration::from_secs(60 * 60));
            if !in_range {
                errors.push(FileError::rule(
                    "responses.background.staleAfter",
                    "expected a whole number and a unit (ms, s, m, h) from 3s to 1h, such as `30s`",
                ));
            }
        }
        if let Some(text) = &self.drain_on_stop
            && !parse_duration(text).is_some_and(|d| d <= Duration::from_secs(10 * 60))
        {
            errors.push(FileError::rule(
                "responses.background.drainOnStop",
                "expected a whole number and a unit (ms, s, m, h) from 0s to 10m, such as `5s`",
            ));
        }
        if let Some(n) = self.max_events
            && !(10..=1_000_000).contains(&n)
        {
            errors.push(FileError::rule(
                "responses.background.maxEvents",
                "expected a whole number from 10 to 1000000",
            ));
        }
        errors
    }

    /// The settings, with the defaults. Run after the rules.
    fn settings(&self) -> crate::background::BackgroundSettings {
        let defaults = crate::background::BackgroundSettings::default();
        crate::background::BackgroundSettings {
            max_running: self.max_running.unwrap_or(defaults.max_running),
            stale_after: self
                .stale_after
                .as_deref()
                .and_then(parse_duration)
                .unwrap_or(defaults.stale_after),
            max_events: self.max_events.unwrap_or(defaults.max_events),
            drain_on_stop: self
                .drain_on_stop
                .as_deref()
                .and_then(parse_duration)
                .unwrap_or(defaults.drain_on_stop),
        }
    }
}

/// `responses.websocket`: the limits of a socket. A socket also lives at most 60 minutes (not a setting).
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct WebsocketSection {
    /// A socket with no frame from the client, and no response running, for this long is closed. A whole number and a
    /// unit (`ms`, `s`, `m`, `h`): `30s`, `5m`. From 1s to 60m, default `5m`.
    pub idle_timeout: Option<String>,
    /// The largest frame, bytes (1024 to 134217728, default 33554432: the HTTP body limit). A larger frame is
    /// refused with the `message_too_large` event and the socket closes with code 1009.
    pub max_message_bytes: Option<u64>,
}

/// A duration written as a whole number and a unit: `ms`, `s`, `m` or `h`.
fn parse_duration(text: &str) -> Option<Duration> {
    let digits = text.find(|c: char| !c.is_ascii_digit())?;
    let (number, unit) = text.split_at(digits);
    let number: u64 = number.parse().ok()?;
    match unit {
        "ms" => Some(Duration::from_millis(number)),
        "s" => Some(Duration::from_secs(number)),
        "m" => number.checked_mul(60).map(Duration::from_secs),
        "h" => number.checked_mul(3600).map(Duration::from_secs),
        _ => None,
    }
}

impl WebsocketSection {
    /// The rules, under `responses.websocket`.
    fn rules(&self) -> Vec<FileError> {
        let mut errors = Vec::new();
        if let Some(text) = &self.idle_timeout {
            let in_range = parse_duration(text)
                .is_some_and(|d| d >= Duration::from_secs(1) && d <= Duration::from_secs(60 * 60));
            if !in_range {
                errors.push(FileError::rule(
                    "responses.websocket.idleTimeout",
                    "expected a whole number and a unit (ms, s, m, h) from 1s to 60m, such as `5m`",
                ));
            }
        }
        if let Some(bytes) = self.max_message_bytes
            && !(1024..=128 << 20).contains(&bytes)
        {
            errors.push(FileError::rule(
                "responses.websocket.maxMessageBytes",
                "expected a whole number of bytes between 1024 and 134217728",
            ));
        }
        errors
    }

    /// The settings, with the defaults. Run after the rules, so a value that does not parse is already refused.
    fn settings(&self) -> crate::responses_ws::WebsocketSettings {
        let defaults = crate::responses_ws::WebsocketSettings::default();
        crate::responses_ws::WebsocketSettings {
            idle_timeout: self
                .idle_timeout
                .as_deref()
                .and_then(parse_duration)
                .unwrap_or(defaults.idle_timeout),
            max_message_bytes: self
                .max_message_bytes
                .and_then(|bytes| usize::try_from(bytes).ok())
                .unwrap_or(defaults.max_message_bytes),
            max_lifetime: defaults.max_lifetime,
        }
    }
}

/// `surfaces`: each provider-compatible surface's prefix. No surface is served at the bare root.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SurfacesSection {
    /// The OpenAI-compatible surface (the Responses API and the model list), default `/openai/v1`.
    #[serde(default)]
    pub openai: SurfaceSection,
    /// Anthropic's Messages surface (the Messages API and its model list), default `/anthropic/v1`.
    #[serde(default)]
    pub anthropic: SurfaceSection,
    /// The speech surface (the live dictation session, `{speech}/stream`), default `/speech/v1`.
    #[serde(default)]
    pub speech: SurfaceSection,
}

/// One surface.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SurfaceSection {
    /// The surface's prefix under `listen.basePath`: `/openai/v1` (the OpenAI surface's default)
    /// serves `/openai/v1/responses`. Never `/`.
    pub base_path: Option<String>,
}

impl SurfacesSection {
    /// The rules, under `surfaces`.
    fn rules(&self) -> Vec<FileError> {
        let mut errors = Vec::new();
        for (key, raw) in [
            ("surfaces.openai.basePath", self.openai.base_path.as_deref()),
            (
                "surfaces.anthropic.basePath",
                self.anthropic.base_path.as_deref(),
            ),
            ("surfaces.speech.basePath", self.speech.base_path.as_deref()),
        ] {
            let refused = BasePath::rules(key, raw);
            if refused.is_empty() && raw == Some("/") {
                errors.push(FileError::rule(
                    key,
                    "must not be `/`: every surface has a prefix of its own, such as `/openai/v1`",
                ));
            }
            errors.extend(refused);
        }
        let prefixes = self.surfaces();
        if prefixes.openai == prefixes.anthropic {
            errors.push(FileError::rule(
                "surfaces.anthropic.basePath",
                "must differ from `surfaces.openai.basePath`: each surface has a prefix of its own",
            ));
        }
        if prefixes.speech == prefixes.openai || prefixes.speech == prefixes.anthropic {
            errors.push(FileError::rule(
                "surfaces.speech.basePath",
                "must differ from the other surfaces' prefixes: each surface has a prefix of its own",
            ));
        }
        errors
    }

    /// The prefixes. Run the rules first.
    fn surfaces(&self) -> Surfaces {
        let mut surfaces = Surfaces::default();
        if let Some(openai) = self.openai.base_path.as_deref().and_then(BasePath::parse) {
            surfaces.openai = openai;
        }
        if let Some(anthropic) = self
            .anthropic
            .base_path
            .as_deref()
            .and_then(BasePath::parse)
        {
            surfaces.anthropic = anthropic;
        }
        if let Some(speech) = self.speech.base_path.as_deref().and_then(BasePath::parse) {
            surfaces.speech = speech;
        }
        surfaces
    }
}

/// `listen`.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ListenSection {
    /// Default `0.0.0.0`.
    pub host: Option<String>,
    /// Default 3010. The platform's `HOST` and `PORT` still win.
    pub port: Option<u16>,
    /// The path the surfaces are served under (default `/`); each surface adds its own prefix
    /// (`surfaces`). The probes and `/.well-known/api-catalog` stay at the root.
    pub base_path: Option<String>,
}

/// `identity`: the gateway authenticates nobody; it reads what the edge stamped (`x-edge-*`, ADR-0068).
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct IdentitySection {
    /// `edge` (default): a request without the edge's verified headers is refused 401. `open`: a request
    /// with none is the account `local-dev`; for a developer's machine only.
    #[serde(default)]
    pub mode: IdentityMode,
    /// The header that holds the verified mark (default `x-edge-verified`).
    pub verified_header: Option<String>,
    /// The value that mark must have (default `1`).
    pub verified_value: Option<String>,
    /// The header that holds the account id (default `x-account-id`).
    pub account_header: Option<String>,
    /// The header that holds the client, if any (default `x-edge-kind`).
    pub client_header: Option<String>,
    /// The signed-agent path (off when absent): a cloud agent's call, signed by `another-signer` and sent here directly,
    /// is checked with the edge's verifier and billed to the person whose device signed the prompt it carries.
    pub signed_agents: Option<SignedAgentsSection>,
}

/// `identity.signedAgents`.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SignedAgentsSection {
    /// The audience a request signature must name: the one `another-signer` signs for (its `audience`).
    pub audience: String,
    /// the identity provider's keys that seal the records, as the edge's `seal`.
    pub seal: SealSection,
    /// The edge's Redis, where the identity provider writes the records.
    pub redis: RedisSection,
    /// The person's signed prompt, which says who pays.
    pub prompt: PromptSection,
    /// The whole signature check's budget, milliseconds (default 1000, at most 10000).
    pub verify_timeout_ms: Option<u64>,
}

/// `identity.signedAgents.seal`.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SealSection {
    /// the identity provider's Ed25519 public keys (hex) that seal `cert:{<kid>}`: a list, so keys overlap in a rotation (ADR-0059).
    pub public_keys_hex: Vec<String>,
    /// Public keys (hex) no record may carry, sealed or not: the published test keys of the vectors. Any hex: it is
    /// compared with a record's request key, which can be a 65-byte P-256 key, so the 32-byte rule of `publicKeysHex`
    /// does not apply.
    #[serde(default)]
    pub refuse_public_keys_hex: Vec<String>,
}

/// `identity.signedAgents.redis`.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct RedisSection {
    /// The connection URL: a mounted file.
    pub url: SecretRef,
    /// `single` (default) or `cluster`.
    #[serde(default)]
    pub mode: RedisMode,
    /// A PEM file of the CA that signs a `rediss://` server's certificate.
    pub ca_file: Option<PathBuf>,
    /// The edge's `redis.keyPrefix` (default `edge:`). The records, the denylists and the replay claims are all read and
    /// written under it, so a revocation the edge sees, the gateway sees, and one signed body is never spent twice.
    #[serde(default = "default_key_prefix")]
    pub key_prefix: String,
    /// The connection and answer timeout, milliseconds (default 150).
    pub timeout_ms: Option<u64>,
}

fn default_key_prefix() -> String {
    adam_service::edge_store::KEY_PREFIX.to_owned()
}

/// How the edge's Redis is deployed.
#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RedisMode {
    /// One node.
    #[default]
    Single,
    /// A Redis cluster: the URL is a seed node.
    Cluster,
}

/// `limits`: how many calls a model takes in a window, per person and in total (decisions of 2026-12-03). Absent, nothing
/// is limited: that is a choice of the deployment, not a mode. Counted in Redis, so every replica sees one count; a Redis
/// that does not answer refuses the call (503), never lets it through.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct LimitsSection {
    /// The length of the fixed window, seconds (1 to 86400, default 60).
    pub window_secs: Option<u64>,
    /// The Redis the counters live in.
    pub redis: LimitsRedisSection,
    /// The limit of a model that has no entry in `models`. Absent: such a model is unlimited.
    pub default: Option<ModelLimitSection>,
    /// A model's own limit, by catalogue id. It replaces `default` for that model, whole.
    #[serde(default)]
    pub models: BTreeMap<String, ModelLimitSection>,
}

/// `responses`: settings of the Responses API (ADR-AG-0001, ADR-AG-0002). Without a store, retrieve, delete and input
/// items answer 501 `response_store_disabled`, and a create behaves as it did before the store.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ResponsesSection {
    /// The WebSocket mode (`GET {openai}/responses` with an upgrade).
    #[serde(default)]
    pub websocket: WebsocketSection,
    /// Background responses (`background: true`).
    #[serde(default)]
    pub background: BackgroundSection,
    /// Where the responses are kept.
    pub store: Option<ResponseStoreSection>,
    /// How long a stored response lives, as a whole number and a unit (`s`, `m`, `h` or `d`): `30d`, the default. It is the
    /// TTL of every key of a response.
    pub retention: Option<String>,
}

/// `responses.store`: exactly one of `memory` and `redis`.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ResponseStoreSection {
    /// Keep the responses in this process (`memory: {}`): tests and one local process. Nothing survives a restart, and
    /// replicas do not share it.
    pub memory: Option<MemoryStoreSection>,
    /// Keep them in the gateway's own Redis, shared by every replica.
    pub redis: Option<ResponsesRedisSection>,
}

/// `responses.store.memory`: no setting.
#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct MemoryStoreSection {}

/// `responses.store.redis`: as `limits.redis`, with a prefix of its own (default `gw:responses:`).
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ResponsesRedisSection {
    /// The connection URL: a mounted file.
    pub url: SecretRef,
    /// `single` (default) or `cluster`.
    #[serde(default)]
    pub mode: RedisMode,
    /// A PEM file of the CA that signs a `rediss://` server's certificate.
    pub ca_file: Option<PathBuf>,
    /// The prefix of every key (default `gw:responses:`).
    #[serde(default = "default_responses_prefix")]
    pub key_prefix: String,
    /// The connection and answer timeout, milliseconds (default 150).
    pub timeout_ms: Option<u64>,
}

fn default_responses_prefix() -> String {
    crate::store::DEFAULT_PREFIX.to_owned()
}

/// A retention such as `30d`: a whole number of at least 1 and a unit, `s`, `m`, `h` or `d`; at most 3650 days.
fn parse_retention(text: &str) -> Result<Duration, &'static str> {
    const RULE: &str =
        "expected a whole number and a unit, `s`, `m`, `h` or `d` (30d), from 1m to 3650d";
    let split = text.len().checked_sub(1).ok_or(RULE)?;
    let (number, unit) = text.split_at_checked(split).ok_or(RULE)?;
    let number: u64 = number.parse().map_err(|_| RULE)?;
    let secs = number
        .checked_mul(match unit {
            "s" => 1,
            "m" => 60,
            "h" => 3_600,
            "d" => 86_400,
            _ => return Err(RULE),
        })
        .ok_or(RULE)?;
    if !(60..=3650 * 86_400).contains(&secs) {
        return Err(RULE);
    }
    Ok(Duration::from_secs(secs))
}

/// The rules of `responses`.
fn responses_rules(section: &ResponsesSection, errors: &mut Vec<FileError>) {
    if let Some(retention) = &section.retention
        && let Err(rule) = parse_retention(retention)
    {
        errors.push(FileError::rule("responses.retention", rule));
    }
    let Some(store) = &section.store else {
        if section.retention.is_some() {
            errors.push(FileError::rule(
                "responses.retention",
                "has no effect without `responses.store`: add a store, or remove it",
            ));
        }
        return;
    };
    match (&store.memory, &store.redis) {
        (None, None) | (Some(_), Some(_)) => errors.push(FileError::rule(
            "responses.store",
            "name exactly one store: `memory: {}` or `redis: { url: ... }`",
        )),
        (_, Some(redis)) => {
            let key = "responses.store.redis";
            only_files(errors, format!("{key}.url"), &redis.url);
            if !adam_service::edge_store::valid_key_prefix(&redis.key_prefix) {
                errors.push(FileError::rule(
                    format!("{key}.keyPrefix"),
                    adam_service::edge_store::KEY_PREFIX_RULE,
                ));
            }
            if redis.timeout_ms == Some(0) {
                errors.push(FileError::rule(
                    format!("{key}.timeoutMs"),
                    "expected at least 1",
                ));
            }
        }
        (Some(_), None) => {}
    }
}

/// One model's limits. A field left out is no limit of that kind.
#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ModelLimitSection {
    /// The most calls one person (`x-account-id`, or a signed agent's run account) makes in a window.
    pub per_account: Option<u64>,
    /// The most calls all callers together make in a window.
    pub total: Option<u64>,
}

/// `limits.redis`: as `identity.signedAgents.redis`, but a Redis of the gateway's own keys (default prefix `llm:`).
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct LimitsRedisSection {
    /// The connection URL: a mounted file.
    pub url: SecretRef,
    /// `single` (default) or `cluster`.
    #[serde(default)]
    pub mode: RedisMode,
    /// A PEM file of the CA that signs a `rediss://` server's certificate.
    pub ca_file: Option<PathBuf>,
    /// The prefix of every counter key (default `llm:`).
    #[serde(default = "default_limits_prefix")]
    pub key_prefix: String,
    /// The connection and answer timeout, milliseconds (default 150).
    pub timeout_ms: Option<u64>,
}

fn default_limits_prefix() -> String {
    "llm:".to_owned()
}

/// The rules of one model's limits (or the default's).
fn one_limit(
    errors: &mut Vec<FileError>,
    at: String,
    limit: &ModelLimitSection,
    allow_empty: bool,
) {
    if limit.per_account == Some(0) {
        errors.push(FileError::rule(
            format!("{at}.perAccount"),
            "expected at least 1; leave it out for no limit",
        ));
    }
    if limit.total == Some(0) {
        errors.push(FileError::rule(
            format!("{at}.total"),
            "expected at least 1; leave it out for no limit",
        ));
    }
    if let (Some(per), Some(total)) = (limit.per_account, limit.total)
        && per > total
    {
        errors.push(FileError::rule(
            at.clone(),
            "perAccount is above total, so it can never apply: lower it or raise total",
        ));
    }
    if !allow_empty && limit.per_account.is_none() && limit.total.is_none() {
        errors.push(FileError::rule(
            at,
            "names no limit: give perAccount or total, or remove it",
        ));
    }
}

/// The rules of `limits`.
fn limits_rules(file: &FileConfig, section: &LimitsSection, errors: &mut Vec<FileError>) {
    let key = "limits";
    if section
        .window_secs
        .is_some_and(|secs| !(1..=86_400).contains(&secs))
    {
        errors.push(FileError::rule(
            format!("{key}.windowSecs"),
            "expected a whole number of seconds from 1 to 86400",
        ));
    }
    only_files(errors, format!("{key}.redis.url"), &section.redis.url);
    if !adam_service::edge_store::valid_key_prefix(&section.redis.key_prefix) {
        errors.push(FileError::rule(
            format!("{key}.redis.keyPrefix"),
            adam_service::edge_store::KEY_PREFIX_RULE,
        ));
    }
    if section.redis.timeout_ms == Some(0) {
        errors.push(FileError::rule(
            format!("{key}.redis.timeoutMs"),
            "expected at least 1",
        ));
    }
    if let Some(default) = &section.default {
        one_limit(errors, format!("{key}.default"), default, false);
    }
    for (id, limit) in &section.models {
        if !file.models.iter().any(|m| &m.id == id) {
            errors.push(FileError::rule(
                format!("{key}.models.{id}"),
                "is not a model of `models`",
            ));
        }
        // A model that lists neither is unlimited, even under a default.
        one_limit(errors, format!("{key}.models.{id}"), limit, true);
    }
    // With the budget enforcing, the section's Redis also counts the in-flight cap (ADR-AG-0004), so a section with
    // only `redis` is the cap alone. Without it, such a section counts nothing.
    let caps =
        BudgetModeSetting::parse(file.budget.mode.as_deref()) == Ok(BudgetModeSetting::Enforce);
    if section.default.is_none() && section.models.is_empty() && !caps {
        errors.push(FileError::rule(
            key,
            "limits nothing: give `default` or `models`, or remove the section",
        ));
    }
}

/// `identity.signedAgents.prompt`: the person's prompt envelope, which a call carries in `Prompt-User-Signature` and
/// `Prompt-Binding`. The person is the `sub` of the record of the key that signed it. The old `broker` key is refused as
/// an unknown field: the orchestrator's credential broker no longer says who pays.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct PromptSection {
    /// The audience an envelope must name: the API origin the person's device signed for (the orchestrator's
    /// `server.publicOrigin`).
    pub audience: String,
    /// The oldest an envelope's `iat` may be, seconds (1 to 604800, default 86400: 24 hours, the owner's decision of
    /// 2026-12-03). An older envelope is refused 403 `prompt_expired`.
    pub max_age_secs: Option<u64>,
    /// The workloads that may present an envelope the person signed for another agent (default `["orchestrator"]`: its
    /// title and description calls summarise any thread). Any other workload's name must be the binding's `agent`
    /// (ADR-0079).
    pub any_agent_workloads: Option<Vec<String>>,
}

/// The rules of `identity.signedAgents`.
fn signed_agents_rules(section: &SignedAgentsSection, errors: &mut Vec<FileError>) {
    let key = "identity.signedAgents";
    if section.audience.trim().is_empty() {
        errors.push(FileError::rule(
            format!("{key}.audience"),
            "name the audience the signer signs for",
        ));
    }
    if section.seal.public_keys_hex.is_empty() {
        errors.push(FileError::rule(
            format!("{key}.seal.publicKeysHex"),
            "name at least one key",
        ));
    }
    for (i, hex_key) in section.seal.public_keys_hex.iter().enumerate() {
        if !hex::decode(hex_key).is_ok_and(|b| b.len() == 32) {
            errors.push(FileError::rule(
                format!("{key}.seal.publicKeysHex[{i}]"),
                "expected 64 hex characters (a 32-byte Ed25519 key)",
            ));
        }
    }
    // The refuse list is compared with a record's request key, which can be a 65-byte P-256 key: any hex, as the edge
    // reads it.
    for (i, hex_key) in section.seal.refuse_public_keys_hex.iter().enumerate() {
        if hex::decode(hex_key).is_err() {
            errors.push(FileError::rule(
                format!("{key}.seal.refusePublicKeysHex[{i}]"),
                "expected hex",
            ));
        }
    }
    only_files(errors, format!("{key}.redis.url"), &section.redis.url);
    if !adam_service::edge_store::valid_key_prefix(&section.redis.key_prefix) {
        errors.push(FileError::rule(
            format!("{key}.redis.keyPrefix"),
            adam_service::edge_store::KEY_PREFIX_RULE,
        ));
    }
    if section.redis.timeout_ms == Some(0) {
        errors.push(FileError::rule(
            format!("{key}.redis.timeoutMs"),
            "expected at least 1",
        ));
    }
    if section
        .verify_timeout_ms
        .is_some_and(|ms| !(1..=10_000).contains(&ms))
    {
        errors.push(FileError::rule(
            format!("{key}.verifyTimeoutMs"),
            "expected a whole number of milliseconds from 1 to 10000",
        ));
    }
    if section.prompt.audience.trim().is_empty() {
        errors.push(FileError::rule(
            format!("{key}.prompt.audience"),
            "name the audience the person's device signs for (the API origin)",
        ));
    }
    if section
        .prompt
        .max_age_secs
        .is_some_and(|secs| !(1..=MAX_PROMPT_AGE_SECS).contains(&secs))
    {
        errors.push(FileError::rule(
            format!("{key}.prompt.maxAgeSecs"),
            "expected a whole number of seconds from 1 to 604800",
        ));
    }
    if section
        .prompt
        .any_agent_workloads
        .as_ref()
        .is_some_and(|names| names.iter().any(|name| name.trim().is_empty()))
    {
        errors.push(FileError::rule(
            format!("{key}.prompt.anyAgentWorkloads"),
            "name each workload, or leave the list out",
        ));
    }
}

/// The longest an envelope may be allowed to live: seven days.
const MAX_PROMPT_AGE_SECS: u64 = 604_800;
/// The default: 24 hours.
const DEFAULT_PROMPT_AGE_SECS: u64 = 86_400;

/// The identity modes.
#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum IdentityMode {
    /// Refuse a request without the edge's headers.
    #[default]
    Edge,
    /// Local development only.
    Open,
}

/// `budget`.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BudgetSection {
    /// `enforce` (default) or `off`. Read as a word so that a removed one gets a clear error.
    pub mode: Option<String>,
    /// Where the balance is read: adam-treasury's `getAllowed` (ADR-0058, slice 3). Without it, `enforce` has no source
    /// and every metered call is a 503 `budget_unavailable`.
    pub treasury: Option<TreasurySection>,
    /// The former name of `treasury`, from before the service was renamed adam-treasury. Still read when `treasury`
    /// is absent, so a deployment moves to the new key when it next changes its file. Both at once are refused.
    pub openbilling: Option<TreasurySection>,
    /// The most metered calls one person has in flight at once, 1 to 1000 (default 4; ADR-AG-0004). A call over it is a 429
    /// `too_many_in_flight`. Counted in the Redis of `limits` (`limits.redis`), so it needs that section; without it the cap
    /// is off and the process warns at start. `mode: off` counts nothing.
    pub max_in_flight: Option<u64>,
}

impl BudgetSection {
    /// The billing section, under its name or its former one.
    pub fn treasury_section(&self) -> Option<&TreasurySection> {
        self.treasury.as_ref().or(self.openbilling.as_ref())
    }
}

/// `budget.treasury`: where adam-treasury is and how long a model call waits for it. Nothing else: adam-treasury runs in
/// its headers mode (no token, adam-treasury ADR 0016) and chooses the currency (adam-treasury ADR 0017).
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct TreasurySection {
    /// adam-treasury's root URL (`/v1` is added), such as its in-cluster Service.
    pub url: String,
    /// The longest a model call waits for the check, in milliseconds (100 to 10000, default 2000). Past it the call is a
    /// 503 `budget_unavailable`.
    pub timeout_ms: Option<u64>,
    /// The debit (ADR-0058, amended 2026-12-03: "Gateway debits"). Absent: the gateway only checks the balance and nothing
    /// moves it down. Present: after each metered answer the gateway hands the same adam-treasury the call's tokens
    /// (`recordRawUsage`), once by the call's event id.
    pub debit: Option<DebitSection>,
}

/// `budget.treasury.debit`: whether and how the gateway debits. Every key is optional.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct DebitSection {
    /// The switch: `false` turns the debit off while the section stays (default true).
    pub enabled: Option<bool>,
    /// Send cache writes as their own meter, `tokens.cache_write` (default false). Off, they stay inside `tokens.input`.
    /// A batch is all-or-nothing in adam-treasury: turn this on only once its price book carries the meter, or each
    /// call's whole debit is refused.
    pub cache_write_meter: Option<bool>,
    /// Most debits waiting or being sent (1 to 1000000, default 10000). Past it a debit is dropped, counted and logged.
    pub queue_capacity: Option<u64>,
    /// Most calls to adam-treasury at once (1 to 64, default 4).
    pub concurrency: Option<u64>,
    /// The first wait before a debit is sent again, in milliseconds (50 to 60000, default 500).
    pub initial_backoff_ms: Option<u64>,
    /// The longest wait before a debit is sent again, in milliseconds (the first wait to 600000, default 60000).
    pub max_backoff_ms: Option<u64>,
    /// How long a stop waits for the queue to empty, in seconds (0 to 120, default 20). What is left then goes to the
    /// outbox.
    pub flush_secs: Option<u64>,
    /// The outbox (ADR-AG-0003): where a debit that leaves the queue unsent waits to be sent again, in the response
    /// store's Redis. On by default when `responses.store.redis` is set; without that Redis there is no outbox.
    pub outbox: Option<OutboxSection>,
}

/// `budget.treasury.debit.outbox`. Every key is optional.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct OutboxSection {
    /// The switch: `false` drops what leaves the queue unsent, as before the outbox (default true).
    pub enabled: Option<bool>,
    /// How many days a debit is sent again before it is given up and counted `expired` (1 to 90, default 7).
    pub park_days: Option<u64>,
    /// The prefix of the outbox's keys (default `gw:debits:`). It must not start the store's prefix, nor start with it.
    pub key_prefix: Option<String>,
}

impl OutboxSection {
    fn on(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
}

/// The rules of `budget.treasury.debit.outbox`, which needs the response store's Redis.
fn outbox_rules(file: &FileConfig, errors: &mut Vec<FileError>) {
    let key = "budget.treasury.debit.outbox";
    let Some(section) = file
        .budget
        .treasury_section()
        .and_then(|t| t.debit.as_ref())
        .and_then(|d| d.outbox.as_ref())
    else {
        return;
    };
    if section.park_days.is_some_and(|d| !(1..=90).contains(&d)) {
        errors.push(FileError::rule(
            format!("{key}.parkDays"),
            "expected a whole number from 1 to 90",
        ));
    }
    let prefix = section
        .key_prefix
        .as_deref()
        .unwrap_or(crate::debit_outbox::DEFAULT_PREFIX);
    if !adam_service::edge_store::valid_key_prefix(prefix) || prefix.is_empty() {
        errors.push(FileError::rule(
            format!("{key}.keyPrefix"),
            adam_service::edge_store::KEY_PREFIX_RULE,
        ));
    }
    if !section.on() {
        return;
    }
    match file.responses.store.as_ref().and_then(|s| s.redis.as_ref()) {
        None => errors.push(FileError::rule(
            key,
            "the outbox lives in the response store's Redis: set `responses.store.redis`, or `enabled: false`",
        )),
        // The store's purge scans `{prefix}{account}:*`: neither prefix may start the other, or one would reach the
        // other's keys.
        Some(redis) if prefix.starts_with(&redis.key_prefix) || redis.key_prefix.starts_with(prefix) => {
            errors.push(FileError::rule(
                format!("{key}.keyPrefix"),
                "must not start the response store's keyPrefix, nor start with it",
            ));
        }
        Some(_) => {}
    }
}

/// The rules of `budget.treasury.debit`.
fn debit_rules(section: &DebitSection, errors: &mut Vec<FileError>) {
    let mut range = |key: &str, value: Option<u64>, low: u64, high: u64| {
        if value.is_some_and(|v| !(low..=high).contains(&v)) {
            errors.push(FileError::rule(
                format!("budget.treasury.debit.{key}"),
                format!("expected a whole number from {low} to {high}"),
            ));
        }
    };
    range("queueCapacity", section.queue_capacity, 1, 1_000_000);
    range("concurrency", section.concurrency, 1, 64);
    range("initialBackoffMs", section.initial_backoff_ms, 50, 60_000);
    range("maxBackoffMs", section.max_backoff_ms, 50, 600_000);
    range("flushSecs", section.flush_secs, 0, 120);
    let first = section.initial_backoff_ms.unwrap_or(500);
    if section.max_backoff_ms.is_some_and(|max| max < first) {
        errors.push(FileError::rule(
            "budget.treasury.debit.maxBackoffMs",
            "must not be below initialBackoffMs",
        ));
    }
}

/// An http(s) URL.
fn http_url(value: &str) -> bool {
    value.starts_with("https://") || value.starts_with("http://")
}

/// The rules of `budget.maxInFlight` (ADR-AG-0004).
fn in_flight_rules(file: &FileConfig, max: u64, errors: &mut Vec<FileError>) {
    let key = "budget.maxInFlight";
    if !(1..=crate::in_flight::MAX_IN_FLIGHT_LIMIT).contains(&max) {
        errors.push(FileError::rule(
            key,
            format!(
                "expected a whole number from 1 to {}",
                crate::in_flight::MAX_IN_FLIGHT_LIMIT
            ),
        ));
    }
    if BudgetModeSetting::parse(file.budget.mode.as_deref()) == Ok(BudgetModeSetting::Off) {
        errors.push(FileError::rule(
            key,
            "`mode: off` counts nothing; remove it or use `enforce`",
        ));
    }
    if file.limits.is_none() {
        errors.push(FileError::rule(
            key,
            "is counted in the Redis of the rate limits: add `limits` with its `redis`, or remove it",
        ));
    }
}

/// The rules of `providers[].maxConcurrent` and `busyRetryAfterSecs` (ADR-AG-NNNN, proposed).
fn max_concurrent_rules(
    key: &str,
    provider: &ProviderSection,
    has_limits: bool,
    errors: &mut Vec<FileError>,
) {
    if provider.busy_retry_after_secs.is_some() && provider.max_concurrent.is_none() {
        errors.push(FileError::rule(
            format!("{key}.busyRetryAfterSecs"),
            "only with `maxConcurrent`",
        ));
    }
    if provider.busy_retry_after_secs == Some(0) {
        errors.push(FileError::rule(
            format!("{key}.busyRetryAfterSecs"),
            "expected at least 1",
        ));
    }
    let Some(max) = provider.max_concurrent else {
        return;
    };
    let at = format!("{key}.maxConcurrent");
    if !(1..=crate::in_flight::MAX_CONCURRENT_LIMIT).contains(&max) {
        errors.push(FileError::rule(
            at.clone(),
            format!(
                "expected a whole number from 1 to {}",
                crate::in_flight::MAX_CONCURRENT_LIMIT
            ),
        ));
    }
    if provider
        .wires
        .iter()
        .any(|w| matches!(w, Wire::Transcriptions | Wire::Speech))
    {
        errors.push(FileError::rule(
            at.clone(),
            "only for a text provider: the speech doors do not use it",
        ));
    }
    if !has_limits {
        errors.push(FileError::rule(
            at,
            "is counted in the Redis of the rate limits: add `limits` with its `redis`, or remove it",
        ));
    }
}

/// The rules of `budget.treasury`.
fn treasury_rules(section: &TreasurySection, mode: Option<&str>, errors: &mut Vec<FileError>) {
    if BudgetModeSetting::parse(mode) == Ok(BudgetModeSetting::Off) {
        errors.push(FileError::rule(
            "budget.treasury",
            "`mode: off` asks nothing; remove the section or use `enforce`",
        ));
    }
    if !http_url(&section.url) {
        errors.push(FileError::rule(
            "budget.treasury.url",
            "expected an http(s) URL",
        ));
    }
    if section
        .timeout_ms
        .is_some_and(|ms| !(100..=10_000).contains(&ms))
    {
        errors.push(FileError::rule(
            "budget.treasury.timeoutMs",
            "expected a whole number of milliseconds from 100 to 10000",
        ));
    }
    if let Some(debit) = &section.debit {
        debit_rules(debit, errors);
    }
}

/// The budget modes, as the file spells them. There is no shadow mode: a limiter that records
/// and refuses nothing sells nothing (the owner, 2026-11-28 and 2026-12-02; decision 245).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BudgetModeSetting {
    /// Do not ask. For a developer's machine, as `identity.mode: open`; never set in a deployment.
    Off,
    /// Ask and refuse: 402 on an empty balance, 503 `budget_unavailable` when it cannot be read.
    #[default]
    Enforce,
}

impl BudgetModeSetting {
    /// The setting a file's word names.
    ///
    /// # Errors
    /// Why the word is not a mode. `shadow` says it was removed.
    pub fn parse(word: Option<&str>) -> Result<Self, &'static str> {
        match word {
            None | Some("enforce") => Ok(Self::Enforce),
            Some("off") => Ok(Self::Off),
            Some("shadow") => Err(
                "`shadow` was removed: the budget gate only enforces, so a call is never let through unmetered; use `enforce`",
            ),
            Some(_) => Err("expected `enforce` or `off`"),
        }
    }
}

/// `usage`.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct UsageSection {
    /// `otel` (default): a log record through the OTLP pipeline. `file`: JSON lines, for a developer.
    #[serde(default)]
    pub sink: UsageSinkSetting,
    /// The file for `sink: file`.
    pub file: Option<PathBuf>,
}

/// Where usage events go.
#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum UsageSinkSetting {
    /// An OpenTelemetry log record.
    #[default]
    Otel,
    /// A JSON-lines file.
    File,
}

/// `telemetry`: the same keys as the other services' files, plus OTLP headers.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct TelemetryFileSection {
    /// `json` (default) or `text`.
    pub log_format: Option<LogFormatSetting>,
    /// A `tracing` filter directive (default `info,tower_http=info`).
    pub log_filter: Option<String>,
    /// The collector's OTLP/HTTP base URL, for spans, metrics and logs. Without it nothing is exported.
    pub otlp_endpoint: Option<String>,
    /// Headers sent with every OTLP request, each value a reference to a mounted file.
    #[serde(default)]
    pub otlp_headers: Vec<HeaderSection>,
}

/// A log line's format.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LogFormatSetting {
    /// Human-readable.
    Text,
    /// One JSON object per line.
    Json,
}

/// One OTLP header.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct HeaderSection {
    /// The header's name.
    pub name: String,
    /// Where its value is.
    pub value: SecretRef,
}

/// One provider.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ProviderSection {
    /// The name models refer to.
    pub id: String,
    /// The base URL of its OpenAI-compatible API, below which `/responses` is. Required, except with
    /// `upstreamWire: anthropic_vertex`, where it defaults to the Vertex AI API root of `vertex.region`.
    #[serde(default)]
    pub base_url: Option<String>,
    /// The wires it speaks as they are. The first slice passes a call through only to a provider that speaks its wire.
    /// `transcriptions` is a speech-to-text provider (with `upstreamWire: openai_transcriptions` or `whisper_cpp`), `speech` a
    /// text-to-speech provider (with `upstreamWire: openai_speech`); each speaks nothing else.
    pub wires: Vec<Wire>,
    /// Its bearer key: `{ file: PATH }`. Absent for a provider that takes none.
    pub api_key: Option<SecretRef>,
    /// `gen_ai.provider.name` (default `openai`).
    pub genai_name: Option<String>,
    /// Seconds to wait for each piece of an answer (default 900; a llama.cpp model that is asleep is slow).
    pub read_timeout_secs: Option<u64>,
    /// The most calls this provider runs at once, 1 to 10000 (ADR-AG-NNNN, proposed). A call over it is a 429 `model_busy` at
    /// once, before the provider is asked. Absent: no cap. Counted in the Redis of `limits` (`limits.redis`), so every replica
    /// shares the count, and it needs that section. For a text provider only (not `transcriptions` or `speech`).
    pub max_concurrent: Option<u64>,
    /// The `Retry-After` of a `model_busy` answer, seconds (default 5, at least 1). Only with `maxConcurrent`.
    pub busy_retry_after_secs: Option<u64>,
    /// How the gateway reaches it: `sse` (default), `websocket` (the Responses WebSocket mode; a refused
    /// upgrade fails the call) or `websocket_then_sse` (SSE only when the upgrade is refused).
    pub transport: Option<TransportMode>,
    /// The wire it speaks upstream: `responses` (default); a named provider's own Chat Completions adapter (`deepinfra`,
    /// `openrouter`, `fireworks`, `together`, `mistral`, ADR-AG-0005); `chat_completions` for a self-hosted server
    /// (llama.cpp, vLLM); `anthropic_messages`, `gemini_generate_content`, `anthropic_bedrock` or `anthropic_vertex`. The
    /// front door stays Responses; the gateway translates. For speech to text: `openai_transcriptions`
    /// (`POST {baseUrl}/audio/transcriptions`) or `whisper_cpp` (`POST {baseUrl}/inference`). For text to speech:
    /// `openai_speech` (`POST {baseUrl}/audio/speech`).
    pub upstream_wire: Option<UpstreamWire>,
    /// The optional Responses endpoints a `responses` upstream implements: `input_tokens` and `compact` (default
    /// none). A listed endpoint is passed through to `{baseUrl}/responses/<endpoint>`; any other is served by the
    /// gateway (ADR-AG-0001). The other upstream wires ignore it.
    #[serde(default)]
    pub supports: Vec<ResponsesEndpoint>,
    /// Whether a `responses` upstream keeps the responses it answers, so a `previous_response_id` can go to it as it is
    /// (default `true`). `false` for a server that speaks the Responses wire but keeps nothing, such as llama.cpp: the
    /// gateway then serves `previous_response_id` from its own response store, as it does for a translated wire, and never
    /// asks the upstream to delete a response (ADR-AG-0001). Only with `upstreamWire: responses`.
    pub keeps_responses: Option<bool>,
    /// What differs on a self-hosted Chat Completions server. Only with `upstreamWire: chat_completions`: a named
    /// provider's differences are in its adapter, not in the file (ADR-AG-0005).
    pub chat: Option<ChatSection>,
    /// What differs per Anthropic provider. Only with `upstreamWire: anthropic_messages` or `anthropic_vertex` (there
    /// without `version` and `auth`).
    pub anthropic: Option<AnthropicSection>,
    /// What differs per Gemini provider. Only with `upstreamWire: gemini_generate_content`.
    pub gemini: Option<GeminiSection>,
    /// What an Amazon Bedrock provider needs. Required with `upstreamWire: anthropic_bedrock`, refused otherwise.
    pub bedrock: Option<BedrockSection>,
    /// Where an Anthropic model on Vertex AI is, and the service account that calls it. Required with, and only with,
    /// `upstreamWire: anthropic_vertex`.
    pub vertex: Option<VertexSection>,
    /// What this provider does with a person's files (ADR-AG-0009, the owner's rows 667 to 670): `native` passes an `input_file`
    /// on with its bytes (only with `upstreamWire: responses`), `extract` sends its text, marked as data, and `refuse` refuses an
    /// `input_file`. Absent: the gateway touches no file or image of a call to this provider. A file by `file_id` also needs
    /// `files.store`; images by id are resolved with any of the three.
    pub files: Option<FilesMode>,
    /// The image formats this provider takes: `png`, `jpeg`, `gif`, `webp`. An image in any other is converted to PNG before the
    /// call leaves (row 670). Absent: what the upstream wire is known to take (`image_convert::accepted_by`). Only with `files`.
    pub image_formats: Option<Vec<ImageKind>>,
}

/// What an Anthropic provider on Google Cloud Vertex AI needs (epic #50, story 3; facts in `provider_vertex.rs`).
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct VertexSection {
    /// The Google Cloud project id.
    pub project: String,
    /// The location: `global`, a multi-region (`us`, `eu`) or a region (`us-east5`). It chooses the host.
    pub region: String,
    /// The service account key, the JSON file Google issues: `{ file: PATH }`.
    pub credentials: SecretRef,
    /// The body's `anthropic_version` (default `vertex-2023-10-16`).
    pub anthropic_version: Option<String>,
}

/// What an Anthropic-on-Amazon-Bedrock provider needs (`upstreamWire: anthropic_bedrock`). Its `baseUrl` is the Bedrock
/// Runtime endpoint, `https://bedrock-runtime.{region}.amazonaws.com`, and its `apiKey` an Amazon Bedrock API key.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BedrockSection {
    /// The AWS region (`us-east-1`). Required. When `baseUrl` is an `amazonaws.com` host, it must name this region.
    pub region: String,
    /// The body's `anthropic_version` (default `bedrock-2023-05-31`, the value AWS's Claude request page requires).
    pub anthropic_version: Option<String>,
    /// `max_tokens` when a call names none: the Messages body requires it (default 8192).
    pub default_max_tokens: Option<u64>,
    /// `default` (no `thinking` field) or `adaptive` (summarized thinking when the call asks for an effort).
    pub thinking: Option<Thinking>,
}

/// What a Gemini provider needs that the others do not (ADR-0058, amended 2026-12-02).
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct GeminiSection {
    /// `default` (`includeThoughts` when a call asks for an effort) or `level` (also `thinkingLevel`; the
    /// value's spelling is *unverified*).
    pub thinking: Option<GeminiThinking>,
}

/// What an Anthropic Messages provider needs that the others do not (ADR-0058, amended 2026-12-02).
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct AnthropicSection {
    /// The `anthropic-version` header (default `2026-10-21`, the value Anthropic's overview and versioning pages show
    /// as current on 2026-12-02; `2023-06-01` is listed as an older version).
    pub version: Option<String>,
    /// `x_api_key` (default) or `bearer`.
    pub auth: Option<Auth>,
    /// `max_tokens` when a call names none: Messages requires it (default 8192).
    pub default_max_tokens: Option<u64>,
    /// `default` (no `thinking` field) or `adaptive` (summarized thinking when the call asks for an effort).
    pub thinking: Option<Thinking>,
}

/// What differs on a self-hosted server that speaks Chat Completions (ADR-0058, amended 2026-12-02; ADR-AG-0005).
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ChatSection {
    /// How the reasoning effort goes: `reasoning_effort` (default), `reasoning_object` (OpenRouter's
    /// `reasoning: {effort}`) or `none`.
    pub reasoning_param: Option<ReasoningParam>,
    /// `max_tokens` (default, accepted everywhere read) or `max_completion_tokens`.
    pub max_tokens_param: Option<MaxTokensParam>,
    /// Send `stream_options.include_usage` (default true). OpenAI and llama.cpp need it; set false for a server that
    /// refuses it.
    pub include_usage: Option<bool>,
}

/// One model.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ModelSection {
    /// The name callers use.
    pub id: String,
    /// What the model does: `text` (default), `transcription` (speech to text, served at
    /// `POST {openai}/audio/transcriptions` by a provider with `wires: [transcriptions]`) or `speech` (text to speech, served at
    /// `POST {openai}/audio/speech` by a provider with `wires: [speech]`). A speech model names `provider` and
    /// `providerModel`, never `upstreams`; its `contextLength`, `maxCompletionTokens` and `displayPricing` may be left out; and
    /// its modalities default to `[audio]` in and `[text]` out for a transcription model, `[text]` in and `[audio]` out for a
    /// `speech` one.
    pub kind: Option<ModelKind>,
    /// The voices a `speech` model offers, as identifiers (`A-Z a-z 0-9 _ . -`, at most 64 characters). When listed, a call's
    /// `voice` must be one of them (else 400 `invalid_voice`). Only with `kind: speech`.
    #[serde(default)]
    pub voices: Vec<String>,
    /// The voice a `speech` call that names none uses. One of `voices` when those are listed. Without it, no voice is sent to
    /// the upstream. Only with `kind: speech`.
    pub default_voice: Option<String>,
    /// A display name (default the id).
    pub name: Option<String>,
    /// `providers[].id`. Leave it out when `upstreams` names the providers.
    pub provider: Option<String>,
    /// The provider's name for it. Leave it out when `upstreams` names the providers.
    pub provider_model: Option<String>,
    /// Several providers that serve the model, each with its share of the calls in percent, instead of `provider` and
    /// `providerModel`. The weights sum to 100. A provider can serve several of its models; each pair is named once.
    #[serde(default)]
    pub upstreams: Vec<UpstreamSection>,
    /// Unix seconds shown as `created` (default 0).
    pub created: Option<u64>,
    /// The context window in tokens. Required (above zero) for a text model.
    #[serde(default)]
    pub context_length: u64,
    /// Default `[text]`.
    pub input_modalities: Option<Vec<String>>,
    /// Default `[text]`.
    pub output_modalities: Option<Vec<String>>,
    /// The request parameters the model honours.
    #[serde(default)]
    pub supported_parameters: Vec<String>,
    /// The provider's context window (default `contextLength`).
    pub top_provider_context_length: Option<u64>,
    /// The most tokens one answer may have. Required (above zero) for a text model.
    #[serde(default)]
    pub max_completion_tokens: u64,
    /// The listed price, for the model list only. Required for a text model.
    pub display_pricing: Option<ModelPricing>,
    /// OpenRouter's `description`.
    pub description: Option<String>,
    /// OpenRouter's `canonical_slug` (default the id).
    pub canonical_slug: Option<String>,
    /// OpenRouter's `hugging_face_id` (default null).
    pub hugging_face_id: Option<String>,
    /// OpenRouter's `architecture.modality`, e.g. `text+image->text` (default: derived from the modality lists).
    pub modality: Option<String>,
    /// OpenRouter's `architecture.tokenizer` (default `Other`).
    pub tokenizer: Option<String>,
    /// OpenRouter's `architecture.instruct_type` (default null).
    pub instruct_type: Option<String>,
    /// OpenRouter's `top_provider.is_moderated` (default false).
    pub is_moderated: Option<bool>,
    /// OpenRouter's `per_request_limits` (default null).
    pub per_request_limits: Option<RequestLimitsSection>,
    /// OpenRouter's `default_parameters`: `temperature`, `top_p`, `top_k`, `frequency_penalty`,
    /// `presence_penalty` or `repetition_penalty`, each a number or null.
    #[serde(default)]
    pub default_parameters: BTreeMap<String, Option<f64>>,
    /// The model's reasoning levels (default: none, listed as null).
    pub reasoning: Option<ReasoningSection>,
    /// The tokenizer for `POST {openai}/responses/input_tokens` when the upstream cannot count: `o200k_base` or
    /// `cl100k_base`. Absent: such a count is refused (400 `input_tokens_unsupported`). Not listed in the model list
    /// (`tokenizer` above is OpenRouter's display field and is unrelated).
    pub count_tokenizer: Option<CountTokenizer>,
    /// OpenRouter's `expiration_date`, `YYYY-MM-DD` (default null).
    pub expiration_date: Option<String>,
    /// OpenRouter's `knowledge_cutoff`, `YYYY-MM-DD` (default null).
    pub knowledge_cutoff: Option<String>,
    /// OpenRouter's `is_open_weight` (default false).
    pub is_open_weight: Option<bool>,
}

/// One provider of a model that several providers serve (`models[].upstreams[]`).
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct UpstreamSection {
    /// `providers[].id`.
    pub provider: String,
    /// The provider's name for the model.
    pub provider_model: String,
    /// Its share of the model's calls, in percent: a whole number from 1 to 100.
    pub weight: u32,
}

impl ModelSection {
    /// The providers that serve the model, with their weights: `upstreams`, or `provider` alone at 100.
    fn upstreams(&self) -> Vec<Upstream> {
        if self.upstreams.is_empty() {
            vec![Upstream {
                provider: self.provider.clone().unwrap_or_default(),
                provider_model: self.provider_model.clone().unwrap_or_default(),
                weight: 100,
            }]
        } else {
            self.upstreams
                .iter()
                .map(|u| Upstream {
                    provider: u.provider.clone(),
                    provider_model: u.provider_model.clone(),
                    weight: u.weight,
                })
                .collect()
        }
    }

    /// The rules of `provider`, `providerModel` and `upstreams`, under `key` (`models[i]`).
    fn upstream_rules(
        &self,
        key: &str,
        providers: &[ProviderSection],
        errors: &mut Vec<FileError>,
    ) {
        let known = |id: &str| providers.iter().any(|p| p.id == id);
        if self.upstreams.is_empty() {
            match (&self.provider, &self.provider_model) {
                (Some(provider), Some(model)) => {
                    if !known(provider) {
                        errors.push(FileError::rule(
                            format!("{key}.provider"),
                            "names no provider of this file",
                        ));
                    }
                    if model.trim().is_empty() {
                        errors.push(FileError::rule(
                            format!("{key}.providerModel"),
                            "must not be empty",
                        ));
                    }
                }
                _ => errors.push(FileError::rule(
                    key.to_owned(),
                    "name `provider` and `providerModel`, or `upstreams`",
                )),
            }
            return;
        }
        if self.provider.is_some() || self.provider_model.is_some() {
            errors.push(FileError::rule(
                key.to_owned(),
                "name `upstreams` or `provider` and `providerModel`, not both",
            ));
        }
        let mut seen = BTreeSet::new();
        let mut total: u64 = 0;
        for (index, upstream) in self.upstreams.iter().enumerate() {
            let at = format!("{key}.upstreams[{index}]");
            total += u64::from(upstream.weight);
            if !(1..=100).contains(&upstream.weight) {
                errors.push(FileError::rule(
                    format!("{at}.weight"),
                    "expected a whole number from 1 to 100",
                ));
            }
            if upstream.provider_model.trim().is_empty() {
                errors.push(FileError::rule(
                    format!("{at}.providerModel"),
                    "must not be empty",
                ));
            }
            if !seen.insert((upstream.provider.as_str(), upstream.provider_model.trim())) {
                errors.push(FileError::rule(
                    format!("{at}.providerModel"),
                    "names this provider and model a second time: add their weights together, or name another \
                     provider for another account or region",
                ));
            }
            if !known(&upstream.provider) {
                errors.push(FileError::rule(
                    format!("{at}.provider"),
                    "names no provider of this file",
                ));
            }
        }
        if total != 100 {
            errors.push(FileError::rule(
                format!("{key}.upstreams"),
                format!("the weights sum to {total}, not 100"),
            ));
        }
    }
}

/// A model's per-request limits.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct RequestLimitsSection {
    /// Most prompt tokens in one request.
    pub prompt_tokens: u64,
    /// Most completion tokens in one request.
    pub completion_tokens: u64,
}

/// A model's reasoning, in OpenRouter's names. An effort is a value of the Responses API's
/// `reasoning.effort`: `none`, `minimal`, `low`, `medium`, `high`, `xhigh` or `max`. When efforts are
/// listed, the gateway refuses a call whose `reasoning.effort` is not one of them (400,
/// `reasoning_effort_not_supported`).
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ReasoningSection {
    /// The model always reasons, so `none` is not a choice (default false).
    pub mandatory: Option<bool>,
    /// Whether it reasons when the caller says nothing (default: not stated).
    pub default_enabled: Option<bool>,
    /// The `reasoning.effort` values it takes (default: none named, nothing refused).
    #[serde(default)]
    pub supported_efforts: Vec<String>,
    /// The effort used when the caller names none; one of `supportedEfforts` (or, with `budgets`, `none` or a key of it).
    pub default_effort: Option<String>,
    /// For a model that takes a token budget and no named level (llama.cpp serving Qwen3.5): the budget in tokens the
    /// gateway sends as `thinking_budget_tokens` for each effort a caller asks for. A proposed entry:
    /// `{ low: 512, medium: 2048, high: 8192, max: null }`. A key is an effort other than `none` (which turns thinking off and
    /// has no budget); a value is at least 1 and below the model's `maxCompletionTokens`, or `null` for a level with no limit
    /// (thinking on, no budget sent) that is still listed. The model then takes `none` (unless `mandatory`) and the keys, and no other effort:
    /// `supportedEfforts` is derived from it and, when also written, must say the same. Only for a model served by providers
    /// with `upstreamWire: responses`. Default: no table, and the call is passed on as it is.
    #[serde(default)]
    pub budgets: BTreeMap<String, Option<u64>>,
}

/// A model's **display** price, in nano-USD per million tokens: the charged price
/// (USD 1 per million is `1000000000`). Nothing computes with it.
#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ModelPricing {
    /// Input tokens.
    pub input_nano_per_million: u64,
    /// Cached input tokens (default: the input price).
    pub cached_input_nano_per_million: Option<u64>,
    /// Output tokens.
    pub output_nano_per_million: u64,
    /// OpenRouter's `pricing.request`, nano-USD per request (default: not listed).
    pub request_nano_usd: Option<u64>,
    /// OpenRouter's `pricing.image`, nano-USD per input image (default: not listed).
    pub image_nano_usd: Option<u64>,
    /// OpenRouter's `pricing.web_search`, nano-USD per search (default: not listed).
    pub web_search_nano_usd: Option<u64>,
    /// OpenRouter's `pricing.internal_reasoning`, nano-USD per million reasoning tokens (default: not listed).
    pub internal_reasoning_nano_per_million: Option<u64>,
    /// OpenRouter's `pricing.input_cache_write`, nano-USD per million cache-write tokens (default: not listed).
    pub input_cache_write_nano_per_million: Option<u64>,
}

/// The parameters whose defaults `/v1/models` may list (the ones OpenRouter lists).
const DEFAULT_PARAMETER_NAMES: [&str; 6] = [
    "temperature",
    "top_p",
    "top_k",
    "frequency_penalty",
    "presence_penalty",
    "repetition_penalty",
];

impl Secrets for FileConfig {
    fn secrets(&self) -> Vec<(&'static str, &SecretRef)> {
        // The keys are many and named by the file; they are resolved in `Config::from_file`.
        Vec::new()
    }
}

fn only_files(errors: &mut Vec<FileError>, key: String, reference: &SecretRef) {
    if !matches!(reference, SecretRef::File(_)) {
        errors.push(FileError::rule(
            key,
            "a secret is a mounted file here: write `{ file: PATH }`",
        ));
    }
}

/// `providers[].vertex`: present exactly with `upstreamWire: anthropic_vertex`, and well formed. The credential file itself
/// is read in [`Config::from_file`].
fn vertex_rules(
    key: &str,
    provider: &ProviderSection,
    wire: UpstreamWire,
    errors: &mut Vec<FileError>,
) {
    let on_vertex = wire == UpstreamWire::AnthropicVertex;
    match (&provider.vertex, on_vertex) {
        (None, true) => errors.push(FileError::rule(
            format!("{key}.vertex"),
            "`upstreamWire: anthropic_vertex` needs a `vertex` section: project, region and credentials",
        )),
        (Some(_), false) => errors.push(FileError::rule(
            format!("{key}.vertex"),
            "only with `upstreamWire: anthropic_vertex`",
        )),
        _ => {}
    }
    if on_vertex {
        if provider.api_key.is_some() {
            errors.push(FileError::rule(
                format!("{key}.apiKey"),
                "an `anthropic_vertex` provider authenticates with `vertex.credentials`, not a key",
            ));
        }
        if let Some(section) = &provider.anthropic {
            if section.version.is_some() {
                errors.push(FileError::rule(
                    format!("{key}.anthropic.version"),
                    "Vertex AI takes the version in the body: set `vertex.anthropicVersion`",
                ));
            }
            if section.auth.is_some() {
                errors.push(FileError::rule(
                    format!("{key}.anthropic.auth"),
                    "Vertex AI takes an OAuth2 token made from `vertex.credentials`",
                ));
            }
        }
    }
    let Some(section) = &provider.vertex else {
        return;
    };
    if !crate::provider_vertex::project_is_valid(&section.project) {
        errors.push(FileError::rule(
            format!("{key}.vertex.project"),
            "expected a Google Cloud project id: lowercase letters, digits and hyphens, starting with a letter",
        ));
    }
    if !crate::provider_vertex::region_is_valid(&section.region) {
        errors.push(FileError::rule(
            format!("{key}.vertex.region"),
            "expected `global`, `us`, `eu` or a region such as `us-east5`",
        ));
    }
    only_files(
        errors,
        format!("{key}.vertex.credentials"),
        &section.credentials,
    );
    if section
        .anthropic_version
        .as_deref()
        .is_some_and(|v| v.trim().is_empty())
    {
        errors.push(FileError::rule(
            format!("{key}.vertex.anthropicVersion"),
            "expected a version, such as `vertex-2023-10-16`",
        ));
    }
}

/// `providers[].bedrock`: required with `upstreamWire: anthropic_bedrock` and refused with any other wire; a region
/// shaped like one, and the one an `amazonaws.com` `baseUrl` names.
fn bedrock_rules(
    key: &str,
    provider: &ProviderSection,
    wire: UpstreamWire,
    errors: &mut Vec<FileError>,
) {
    let bedrock = wire == UpstreamWire::AnthropicBedrock;
    let Some(section) = &provider.bedrock else {
        if bedrock {
            errors.push(FileError::rule(
                format!("{key}.bedrock"),
                "required with `upstreamWire: anthropic_bedrock`: write `bedrock: {{ region: us-east-1 }}`",
            ));
        }
        return;
    };
    if !bedrock {
        errors.push(FileError::rule(
            format!("{key}.bedrock"),
            "only with `upstreamWire: anthropic_bedrock`",
        ));
    }
    if !is_region(&section.region) {
        errors.push(FileError::rule(
            format!("{key}.bedrock.region"),
            "expected an AWS region such as `us-east-1`",
        ));
    } else if let Ok(url) = reqwest::Url::parse(provider.base_url.as_deref().unwrap_or_default())
        && let Some(host) = url.host_str()
        && host.ends_with(".amazonaws.com")
        && !host.contains(&format!(".{}.", section.region))
    {
        errors.push(FileError::rule(
            format!("{key}.baseUrl"),
            "an amazonaws.com host of another region than bedrock.region",
        ));
    }
    if section
        .anthropic_version
        .as_deref()
        .is_some_and(|v| v.trim().is_empty())
    {
        errors.push(FileError::rule(
            format!("{key}.bedrock.anthropicVersion"),
            format!("must not be empty (default `{BEDROCK_VERSION}`)"),
        ));
    }
    if section.default_max_tokens == Some(0) {
        errors.push(FileError::rule(
            format!("{key}.bedrock.defaultMaxTokens"),
            "expected at least 1",
        ));
    }
}

impl Rules for FileConfig {
    fn rules(&self) -> Vec<FileError> {
        let mut errors = self.catalog.rules("catalog");
        errors.extend(BasePath::rules(
            "listen.basePath",
            self.listen.base_path.as_deref(),
        ));
        errors.extend(self.surfaces.rules());
        errors.extend(self.responses.websocket.rules());
        errors.extend(self.responses.background.rules());
        errors.extend(crate::own_keys::config::rules(self));
        errors.extend(crate::project::config::rules(self));
        if self.listen.port == Some(0) {
            errors.push(FileError::rule(
                "listen.port",
                "expected a whole number between 1 and 65535",
            ));
        }
        for (key, header) in [
            ("identity.verifiedHeader", &self.identity.verified_header),
            ("identity.accountHeader", &self.identity.account_header),
            ("identity.clientHeader", &self.identity.client_header),
        ] {
            if let Some(name) = header
                && HeaderName::try_from(name.to_ascii_lowercase()).is_err()
            {
                errors.push(FileError::rule(key, "not a valid header name"));
            }
        }
        if self.identity.verified_value.as_deref() == Some("") {
            errors.push(FileError::rule(
                "identity.verifiedValue",
                "a value that every request could carry is not a check; give one",
            ));
        }
        if let Err(reason) = BudgetModeSetting::parse(self.budget.mode.as_deref()) {
            errors.push(FileError::rule("budget.mode", reason));
        }
        // `off` lets every call through unpaid, so it is for a developer's machine only: the file must say so with
        // `identity.mode: open` too. A deployment, which reads the edge's identity, cannot turn the budget off (the
        // owner, 2026-12-04: no mode may let a user bypass payment).
        if BudgetModeSetting::parse(self.budget.mode.as_deref()) == Ok(BudgetModeSetting::Off)
            && self.identity.mode != IdentityMode::Open
        {
            errors.push(FileError::rule(
                "budget.mode",
                "`off` lets every call through unpaid; it is for a developer's machine, with `identity.mode: open`",
            ));
        }
        if self.budget.treasury.is_some() && self.budget.openbilling.is_some() {
            errors.push(FileError::rule(
                "budget.openbilling",
                "the former name of budget.treasury; set one of them, not both",
            ));
        }
        if let Some(section) = self.budget.treasury_section() {
            treasury_rules(section, self.budget.mode.as_deref(), &mut errors);
        }
        if let Some(max) = self.budget.max_in_flight {
            in_flight_rules(self, max, &mut errors);
        }
        if let Some(section) = &self.identity.signed_agents {
            signed_agents_rules(section, &mut errors);
        }
        if let Some(section) = &self.limits {
            limits_rules(self, section, &mut errors);
        }
        responses_rules(&self.responses, &mut errors);
        outbox_rules(self, &mut errors);
        reconcile_rules(self, &mut errors);
        files_rules(self, &mut errors);
        match (self.usage.sink, &self.usage.file) {
            (UsageSinkSetting::File, None) => {
                errors.push(FileError::rule("usage.file", "`sink: file` needs a file"))
            }
            (UsageSinkSetting::Otel, Some(_)) => errors.push(FileError::rule(
                "usage.file",
                "only `sink: file` takes a file",
            )),
            _ => {}
        }
        if self.usage.sink == UsageSinkSetting::Otel && self.telemetry.otlp_endpoint.is_none() {
            errors.push(FileError::rule(
                "usage.sink",
                "`otel` needs telemetry.otlpEndpoint; set it, or use `sink: file` for a development run",
            ));
        }
        if let Some(endpoint) = &self.telemetry.otlp_endpoint
            && !(endpoint.starts_with("http://") || endpoint.starts_with("https://"))
        {
            errors.push(FileError::rule(
                "telemetry.otlpEndpoint",
                "expected an http(s) URL",
            ));
        }
        if self.telemetry.otlp_endpoint.is_none() && !self.telemetry.otlp_headers.is_empty() {
            errors.push(FileError::rule(
                "telemetry.otlpHeaders",
                "headers need telemetry.otlpEndpoint",
            ));
        }
        for (index, header) in self.telemetry.otlp_headers.iter().enumerate() {
            let key = format!("telemetry.otlpHeaders[{index}]");
            if HeaderName::try_from(header.name.to_ascii_lowercase()).is_err() {
                errors.push(FileError::rule(
                    format!("{key}.name"),
                    "not a valid header name",
                ));
            }
            only_files(&mut errors, format!("{key}.value"), &header.value);
        }
        speech_section_rules(&self.speech.transcription, &mut errors);
        synthesis_section_rules(&self.speech.synthesis, &mut errors);
        stream_rules(&self.speech.stream, &mut errors);
        stream_model_rules(self, &mut errors);
        let mut provider_ids = BTreeSet::new();
        for (index, provider) in self.providers.iter().enumerate() {
            let key = format!("providers[{index}]");
            if provider.id.trim().is_empty() || !provider_ids.insert(provider.id.as_str()) {
                errors.push(FileError::rule(
                    format!("{key}.id"),
                    "must be non-empty and unique",
                ));
            }
            let wire = provider.upstream_wire.unwrap_or_default();
            match &provider.base_url {
                Some(url) if !(url.starts_with("https://") || url.starts_with("http://")) => {
                    errors.push(FileError::rule(
                        format!("{key}.baseUrl"),
                        "expected an http(s) URL",
                    ));
                }
                None if wire != UpstreamWire::AnthropicVertex => errors.push(FileError::rule(
                    format!("{key}.baseUrl"),
                    "required (only `upstreamWire: anthropic_vertex` derives it from `vertex.region`)",
                )),
                _ => {}
            }
            vertex_rules(&key, provider, wire, &mut errors);
            speech_rules(&key, provider, wire, &mut errors);
            if provider.wires.is_empty() {
                errors.push(FileError::rule(
                    format!("{key}.wires"),
                    "name at least one wire",
                ));
            }
            max_concurrent_rules(&key, provider, self.limits.is_some(), &mut errors);
            if provider.read_timeout_secs == Some(0) {
                errors.push(FileError::rule(
                    format!("{key}.readTimeoutSecs"),
                    "expected at least 1",
                ));
            }
            if let Some(reference) = &provider.api_key {
                only_files(&mut errors, format!("{key}.apiKey"), reference);
            }
            let chat = wire == UpstreamWire::ChatCompletions;
            if provider.gemini.is_some() && wire != UpstreamWire::GeminiGenerateContent {
                errors.push(FileError::rule(
                    format!("{key}.gemini"),
                    "only with `upstreamWire: gemini_generate_content`",
                ));
            }
            if provider.anthropic.is_some()
                && !matches!(
                    wire,
                    UpstreamWire::AnthropicMessages | UpstreamWire::AnthropicVertex
                )
            {
                errors.push(FileError::rule(
                    format!("{key}.anthropic"),
                    "only with `upstreamWire: anthropic_messages` or `anthropic_vertex`",
                ));
            }
            if provider
                .anthropic
                .as_ref()
                .and_then(|a| a.default_max_tokens)
                == Some(0)
            {
                errors.push(FileError::rule(
                    format!("{key}.anthropic.defaultMaxTokens"),
                    "expected at least 1",
                ));
            }
            bedrock_rules(&key, provider, wire, &mut errors);
            if provider.files == Some(FilesMode::Native) && wire != UpstreamWire::Responses {
                errors.push(FileError::rule(
                    format!("{key}.files"),
                    "`native` only with `upstreamWire: responses`: no other wire carries an `input_file`; use `extract`",
                ));
            }
            if provider.image_formats.is_some() && provider.files.is_none() {
                errors.push(FileError::rule(
                    format!("{key}.imageFormats"),
                    "only with `files`",
                ));
            }
            if provider.image_formats.as_ref().is_some_and(Vec::is_empty) {
                errors.push(FileError::rule(
                    format!("{key}.imageFormats"),
                    "name at least one format",
                ));
            }
            if provider.chat.is_some() && !chat {
                errors.push(FileError::rule(
                    format!("{key}.chat"),
                    "only with `upstreamWire: chat_completions`",
                ));
            }
            if provider.keeps_responses.is_some() && wire != UpstreamWire::Responses {
                errors.push(FileError::rule(
                    format!("{key}.keepsResponses"),
                    "only with `upstreamWire: responses`: the gateway keeps every other wire's responses itself",
                ));
            }
            if wire != UpstreamWire::Responses
                && provider.transport.is_some_and(|t| t != TransportMode::Sse)
            {
                errors.push(FileError::rule(
                    format!("{key}.transport"),
                    "only a Responses provider can be `websocket` (no provider read has a WebSocket mode for another wire)",
                ));
            }
        }
        if self.models.is_empty() {
            errors.push(FileError::rule("models", "name at least one model"));
        }
        let mut model_ids = BTreeSet::new();
        for (index, model) in self.models.iter().enumerate() {
            let key = format!("models[{index}]");
            if model.id.trim().is_empty() || !model_ids.insert(model.id.as_str()) {
                errors.push(FileError::rule(
                    format!("{key}.id"),
                    "must be non-empty and unique",
                ));
            }
            model.upstream_rules(&key, &self.providers, &mut errors);
            let speech_model = matches!(
                model.kind,
                Some(ModelKind::Transcription | ModelKind::Speech)
            );
            if !speech_model && (model.context_length == 0 || model.max_completion_tokens == 0) {
                errors.push(FileError::rule(
                    key.clone(),
                    "contextLength and maxCompletionTokens must be above zero",
                ));
            }
            if !speech_model && model.display_pricing.is_none() {
                errors.push(FileError::rule(
                    format!("{key}.displayPricing"),
                    "required for a text model",
                ));
            }
            model_kind_rules(model, &key, &self.providers, &mut errors);
            let p = model.display_pricing.unwrap_or_default();
            for (name, price) in [
                ("inputNanoPerMillion", p.input_nano_per_million),
                (
                    "cachedInputNanoPerMillion",
                    p.cached_input_nano_per_million.unwrap_or(0),
                ),
                ("outputNanoPerMillion", p.output_nano_per_million),
                ("requestNanoUsd", p.request_nano_usd.unwrap_or(0)),
                ("imageNanoUsd", p.image_nano_usd.unwrap_or(0)),
                ("webSearchNanoUsd", p.web_search_nano_usd.unwrap_or(0)),
                (
                    "internalReasoningNanoPerMillion",
                    p.internal_reasoning_nano_per_million.unwrap_or(0),
                ),
                (
                    "inputCacheWriteNanoPerMillion",
                    p.input_cache_write_nano_per_million.unwrap_or(0),
                ),
            ] {
                if price > MAX_PRICE {
                    errors.push(FileError::rule(
                        format!("{key}.displayPricing.{name}"),
                        "is not a plausible price",
                    ));
                }
            }
            model_extras_rules(model, &key, &self.providers, &mut errors);
        }
        errors
    }
}

/// Whether a provider speaks speech to text.
fn is_transcription_provider(provider: &ProviderSection) -> bool {
    provider.wires.contains(&Wire::Transcriptions)
}

/// Whether a provider speaks text to speech.
fn is_synthesis_provider(provider: &ProviderSection) -> bool {
    provider.wires.contains(&Wire::Speech)
}

/// The rules of a speech provider: `wires: [transcriptions]` goes with `upstreamWire: openai_transcriptions` or `whisper_cpp`,
/// `wires: [speech]` with `upstreamWire: openai_speech`, each alone, and with nothing that belongs to a text wire.
fn speech_rules(
    key: &str,
    provider: &ProviderSection,
    wire: UpstreamWire,
    errors: &mut Vec<FileError>,
) {
    let transcription = is_transcription_provider(provider);
    let synthesis = is_synthesis_provider(provider);
    let speech = transcription || synthesis;
    if speech && provider.wires.len() != 1 {
        errors.push(FileError::rule(
            format!("{key}.wires"),
            "`transcriptions` and `speech` are providers of their own: each speaks no other wire; name another provider for text",
        ));
    }
    if transcription && !wire.is_transcription() {
        errors.push(FileError::rule(
            format!("{key}.upstreamWire"),
            "a `transcriptions` provider needs `upstreamWire: openai_transcriptions` or `whisper_cpp`",
        ));
    }
    if synthesis && !wire.is_synthesis() {
        errors.push(FileError::rule(
            format!("{key}.upstreamWire"),
            "a `speech` provider needs `upstreamWire: openai_speech`",
        ));
    }
    if wire.is_transcription() && !transcription {
        errors.push(FileError::rule(
            format!("{key}.wires"),
            "this `upstreamWire` serves speech to text only: name `wires: [transcriptions]`",
        ));
    }
    if wire.is_synthesis() && !synthesis {
        errors.push(FileError::rule(
            format!("{key}.wires"),
            "this `upstreamWire` serves text to speech only: name `wires: [speech]`",
        ));
    }
    if speech {
        if provider.files.is_some() || provider.image_formats.is_some() {
            errors.push(FileError::rule(
                format!("{key}.files"),
                "not with `transcriptions` or `speech`: a speech provider reads no file of a person's",
            ));
        }
        if !provider.supports.is_empty() {
            errors.push(FileError::rule(
                format!("{key}.supports"),
                "not with `transcriptions` or `speech`: it lists Responses endpoints",
            ));
        }
    }
}

/// Whether a voice is an identifier: `A-Z a-z 0-9 _ . -`, 1 to 64 characters. The only voices the gateway puts in a usage record.
#[must_use]
pub fn is_voice_identifier(voice: &str) -> bool {
    (1..=64).contains(&voice.len())
        && voice
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// The rules of a model's `kind`: a transcription or speech model is served by one provider of its own wire, a text model by
/// providers that are not speech ones.
fn model_kind_rules(
    model: &ModelSection,
    key: &str,
    providers: &[ProviderSection],
    errors: &mut Vec<FileError>,
) {
    let kind = model.kind.unwrap_or_default();
    let speech_model = kind != ModelKind::Text;
    if speech_model && !model.upstreams.is_empty() {
        errors.push(FileError::rule(
            format!("{key}.upstreams"),
            "not with `kind: transcription` or `kind: speech`: name `provider` and `providerModel`",
        ));
    }
    let named: Vec<&str> = if model.upstreams.is_empty() {
        model.provider.iter().map(String::as_str).collect()
    } else {
        model
            .upstreams
            .iter()
            .map(|u| u.provider.as_str())
            .collect()
    };
    for id in named {
        let Some(provider) = providers.iter().find(|p| p.id == id) else {
            continue;
        };
        let (own, other) = match kind {
            ModelKind::Transcription => (
                is_transcription_provider(provider),
                is_synthesis_provider(provider),
            ),
            ModelKind::Speech => (
                is_synthesis_provider(provider),
                is_transcription_provider(provider),
            ),
            ModelKind::Text => (
                !(is_transcription_provider(provider) || is_synthesis_provider(provider)),
                false,
            ),
        };
        if speech_model && !own {
            errors.push(FileError::rule(
                format!("{key}.provider"),
                match kind {
                    ModelKind::Speech => "a `speech` model needs a provider with `wires: [speech]`",
                    _ => "a `transcription` model needs a provider with `wires: [transcriptions]`",
                },
            ));
        }
        if !speech_model && !own && !other {
            errors.push(FileError::rule(
                format!("{key}.provider"),
                "a provider with `wires: [transcriptions]` or `wires: [speech]` serves only a model of `kind: transcription` or `kind: speech`",
            ));
        }
    }
    if kind != ModelKind::Speech {
        if !model.voices.is_empty() {
            errors.push(FileError::rule(
                format!("{key}.voices"),
                "only with `kind: speech`",
            ));
        }
        if model.default_voice.is_some() {
            errors.push(FileError::rule(
                format!("{key}.defaultVoice"),
                "only with `kind: speech`",
            ));
        }
    } else {
        for (index, voice) in model.voices.iter().enumerate() {
            if !is_voice_identifier(voice) {
                errors.push(FileError::rule(
                    format!("{key}.voices[{index}]"),
                    "a voice is an identifier: letters, digits, `_`, `.` and `-`, 1 to 64 characters",
                ));
            }
        }
        if let Some(voice) = &model.default_voice {
            if !is_voice_identifier(voice) {
                errors.push(FileError::rule(
                    format!("{key}.defaultVoice"),
                    "a voice is an identifier: letters, digits, `_`, `.` and `-`, 1 to 64 characters",
                ));
            } else if !model.voices.is_empty() && !model.voices.contains(voice) {
                errors.push(FileError::rule(
                    format!("{key}.defaultVoice"),
                    "must be one of `voices`",
                ));
            }
        }
    }
    if speech_model {
        for (name, modalities) in [
            ("inputModalities", &model.input_modalities),
            ("outputModalities", &model.output_modalities),
        ] {
            if modalities.as_ref().is_some_and(Vec::is_empty) {
                errors.push(FileError::rule(
                    format!("{key}.{name}"),
                    "name at least one modality, or leave it out",
                ));
            }
        }
    }
}

/// `speech.stream.defaultModel` names a model of `kind: transcription`.
fn stream_model_rules(file: &FileConfig, errors: &mut Vec<FileError>) {
    let Some(id) = file.speech.stream.default_model.as_deref() else {
        return;
    };
    let speech = file
        .models
        .iter()
        .any(|m| m.id == id && m.kind == Some(ModelKind::Transcription));
    if !speech {
        errors.push(FileError::rule(
            "speech.stream.defaultModel",
            "must name a model of `kind: transcription`",
        ));
    }
}

/// The rules of `speech.synthesis`.
fn synthesis_section_rules(section: &SynthesisSection, errors: &mut Vec<FileError>) {
    for (key, value, high) in [
        (
            "maxInputChars",
            section.max_input_chars,
            MAX_SYNTHESIS_CHARS,
        ),
        (
            "maxAudioBytes",
            section.max_audio_bytes,
            MAX_SYNTHESIS_AUDIO,
        ),
        (
            "timeoutSeconds",
            section.timeout_seconds,
            MAX_SYNTHESIS_TIMEOUT,
        ),
    ] {
        if let Some(value) = value
            && !(1..=high).contains(&value)
        {
            errors.push(FileError::rule(
                format!("speech.synthesis.{key}"),
                format!("expected 1 to {high}"),
            ));
        }
    }
}

/// The rules of `speech.transcription`.
fn speech_section_rules(section: &TranscriptionSection, errors: &mut Vec<FileError>) {
    if let Some(seconds) = section.max_seconds
        && !(1..=MAX_TRANSCRIPTION_SECONDS).contains(&seconds)
    {
        errors.push(FileError::rule(
            "speech.transcription.maxSeconds",
            format!("expected 1 to {MAX_TRANSCRIPTION_SECONDS}"),
        ));
    }
    if let Some(bytes) = section.max_body_bytes
        && !(1..=MAX_TRANSCRIPTION_BODY).contains(&bytes)
    {
        errors.push(FileError::rule(
            "speech.transcription.maxBodyBytes",
            format!("expected 1 to {MAX_TRANSCRIPTION_BODY}"),
        ));
    }
}

/// The rules for the OpenRouter fields and the reasoning levels of one model.
fn model_extras_rules(
    model: &ModelSection,
    key: &str,
    providers: &[ProviderSection],
    errors: &mut Vec<FileError>,
) {
    for (name, value) in [
        ("canonicalSlug", &model.canonical_slug),
        ("modality", &model.modality),
        ("tokenizer", &model.tokenizer),
    ] {
        if value.as_deref().is_some_and(|v| v.trim().is_empty()) {
            errors.push(FileError::rule(
                format!("{key}.{name}"),
                "must not be empty; leave it out",
            ));
        }
    }
    for (name, value) in [
        ("expirationDate", &model.expiration_date),
        ("knowledgeCutoff", &model.knowledge_cutoff),
    ] {
        if let Some(date) = value
            && chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").is_err()
        {
            errors.push(FileError::rule(
                format!("{key}.{name}"),
                "must be a date as YYYY-MM-DD",
            ));
        }
    }
    if let Some(limits) = model.per_request_limits
        && (limits.prompt_tokens == 0 || limits.completion_tokens == 0)
    {
        errors.push(FileError::rule(
            format!("{key}.perRequestLimits"),
            "promptTokens and completionTokens must be above zero",
        ));
    }
    for (name, value) in &model.default_parameters {
        if !DEFAULT_PARAMETER_NAMES.contains(&name.as_str()) {
            errors.push(FileError::rule(
                format!("{key}.defaultParameters.{name}"),
                "is not a parameter with a listed default (temperature, top_p, top_k, frequency_penalty, presence_penalty, repetition_penalty)",
            ));
        } else if value.is_some_and(|v| !v.is_finite()) {
            errors.push(FileError::rule(
                format!("{key}.defaultParameters.{name}"),
                "expected a number or null",
            ));
        }
    }
    let Some(reasoning) = &model.reasoning else {
        return;
    };
    let at = format!("{key}.reasoning");
    let mut seen = BTreeSet::new();
    for effort in &reasoning.supported_efforts {
        if !REASONING_EFFORTS.contains(&effort.as_str()) {
            errors.push(FileError::rule(
                format!("{at}.supportedEfforts"),
                "each effort must be a Responses API `reasoning.effort` value: none, minimal, low, medium, high, xhigh or max",
            ));
        } else if !seen.insert(effort.as_str()) {
            errors.push(FileError::rule(
                format!("{at}.supportedEfforts"),
                "lists an effort twice",
            ));
        }
    }
    let efforts = if reasoning.budgets.is_empty() {
        reasoning.supported_efforts.clone()
    } else {
        budget_rules(model, reasoning, &at, providers, errors);
        efforts_of_budgets(reasoning)
    };
    if let Some(default) = &reasoning.default_effort
        && !efforts.contains(default)
    {
        errors.push(FileError::rule(
            format!("{at}.defaultEffort"),
            if reasoning.budgets.is_empty() {
                "must be one of supportedEfforts"
            } else {
                "must be `none` (when the model is not mandatory) or a key of budgets"
            },
        ));
    }
    if reasoning.mandatory == Some(true) && reasoning.supported_efforts.iter().any(|e| e == "none")
    {
        errors.push(FileError::rule(
            format!("{at}.mandatory"),
            "a model that always reasons cannot list the effort `none`",
        ));
    }
    if !model.supported_parameters.iter().any(|p| p == "reasoning") {
        errors.push(FileError::rule(
            format!("{key}.supportedParameters"),
            "a model with `reasoning` levels must list `reasoning` as a supported parameter",
        ));
    }
}

/// The efforts a table of budgets gives a model, lowest first: `none` when the model may also not reason, then each key of
/// the table in the order of [`REASONING_EFFORTS`]. A key that is not an effort is left out (the load refuses it).
fn efforts_of_budgets(reasoning: &ReasoningSection) -> Vec<String> {
    let mut efforts = Vec::new();
    if reasoning.mandatory != Some(true) {
        efforts.push("none".to_owned());
    }
    efforts.extend(
        REASONING_EFFORTS
            .iter()
            .filter(|effort| **effort != "none" && reasoning.budgets.contains_key(**effort))
            .map(|effort| (*effort).to_owned()),
    );
    efforts
}

/// The rules of `reasoning.budgets` (a non-empty table): its keys and values, its agreement with `supportedEfforts`, and the
/// providers that would drop the field it makes the gateway send.
fn budget_rules(
    model: &ModelSection,
    reasoning: &ReasoningSection,
    at: &str,
    providers: &[ProviderSection],
    errors: &mut Vec<FileError>,
) {
    let at = format!("{at}.budgets");
    for (effort, tokens) in &reasoning.budgets {
        if !REASONING_EFFORTS.contains(&effort.as_str()) {
            errors.push(FileError::rule(
                format!("{at}.{effort}"),
                "each key must be a Responses API `reasoning.effort` value: minimal, low, medium, high, xhigh or max",
            ));
        } else if effort == "none" {
            errors.push(FileError::rule(
                format!("{at}.none"),
                "`none` turns thinking off and has no budget",
            ));
        } else if *tokens == Some(0) {
            errors.push(FileError::rule(
                format!("{at}.{effort}"),
                "a budget must be at least 1 token",
            ));
        } else if model.max_completion_tokens > 0
            && tokens.is_some_and(|n| n >= model.max_completion_tokens)
        {
            errors.push(FileError::rule(
                format!("{at}.{effort}"),
                "a budget must be below the model's maxCompletionTokens",
            ));
        }
    }
    if !reasoning.supported_efforts.is_empty() {
        let derived = efforts_of_budgets(reasoning);
        let derived: BTreeSet<&str> = derived.iter().map(String::as_str).collect();
        let listed: BTreeSet<&str> = reasoning
            .supported_efforts
            .iter()
            .map(String::as_str)
            .collect();
        if derived != listed {
            errors.push(FileError::rule(
                at.clone(),
                "supportedEfforts must list the efforts the budgets give (`none` when the model is not mandatory, and each key of budgets), or be left out",
            ));
        }
    }
    // Only a Responses provider passes the body on, so only there does `thinking_budget_tokens` reach the server.
    for upstream in model.upstreams() {
        if let Some(provider) = providers.iter().find(|p| p.id == upstream.provider)
            && provider.upstream_wire.unwrap_or_default() != UpstreamWire::Responses
        {
            errors.push(FileError::rule(
                at.clone(),
                "only for a model served by providers with `upstreamWire: responses`: another wire would drop `thinking_budget_tokens`",
            ));
            break;
        }
    }
}

/// A provider, with its key read.
#[derive(Clone, Debug)]
pub struct ProviderSettings {
    /// The id.
    pub id: String,
    /// The base URL.
    pub base_url: String,
    /// The wires it speaks.
    pub wires: Vec<Wire>,
    /// The bearer key. Prints `<redacted>`.
    pub key: Option<SecretString>,
    /// `gen_ai.provider.name`.
    pub genai_name: String,
    /// The wait for each piece of an answer.
    pub read_timeout: Duration,
    /// The most calls it runs at once (`maxConcurrent`), when it is capped.
    pub max_concurrent: Option<u64>,
    /// The `Retry-After` of a `model_busy` answer, seconds.
    pub busy_retry_after_secs: u64,
    /// How it is reached.
    pub transport: TransportMode,
    /// The wire it speaks upstream.
    pub upstream_wire: UpstreamWire,
    /// The optional Responses endpoints it implements.
    pub supports: Vec<ResponsesEndpoint>,
    /// Whether a Responses upstream keeps the responses it answers (`keepsResponses`, default `true`).
    pub keeps_responses: bool,
    /// The Chat Completions differences.
    pub chat: ChatFlavour,
    /// The Anthropic differences.
    pub anthropic: AnthropicSettings,
    /// The Gemini differences.
    pub gemini: GeminiSettings,
    /// The Amazon Bedrock settings (the defaults for a provider of another wire).
    pub bedrock: BedrockSettings,
    /// With `upstreamWire: anthropic_vertex`: where the model is, and the service account read from its file.
    pub vertex: Option<VertexProvider>,
    /// What it does with a person's files and images, when `files` is set.
    pub files: Option<ProviderFiles>,
}

/// `providers[].vertex`, resolved: the settings and the service account key, read and checked at start.
#[derive(Clone, Debug)]
pub struct VertexProvider {
    /// Project, region and the body's version.
    pub settings: crate::provider_vertex::VertexSettings,
    /// The key. Prints its email and token endpoint, never the key.
    pub account: std::sync::Arc<crate::provider_vertex::ServiceAccount>,
}

/// Where usage events go, resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UsageDestination {
    /// A log record through OTLP.
    Otel,
    /// A JSON-lines file.
    File(PathBuf),
}

/// `budget.treasury`, resolved.
#[derive(Clone, Debug)]
pub struct TreasurySettings {
    /// adam-treasury's root URL.
    pub url: String,
    /// The bound of one whole check.
    pub timeout: Duration,
    /// The debit, when the file turns it on.
    pub debit: Option<crate::debit::DebitSettings>,
    /// The debit's outbox (ADR-AG-0003), when the debit is on and the response store is a Redis: it lives there.
    pub outbox: Option<crate::debit_outbox::OutboxSettings>,
}

/// What `adam-gateway reconcile` runs with (ADR-AG-0008), resolved from `reconcile`, `budget.treasury` and `telemetry`
/// alone: no provider, no Redis and no key but the read-only S3 credential is read.
#[derive(Clone, Debug)]
pub struct ReconcileRun {
    /// How many days back the window reaches.
    pub lookback_days: u64,
    /// Records younger than this are left alone.
    pub settle_minutes: u64,
    /// adam-treasury's intake window, in days.
    pub intake_window_days: u64,
    /// The archive's layout.
    pub partition: crate::reconcile::Partition,
    /// The archive's store.
    pub s3: crate::s3::S3Settings,
    /// adam-treasury, as the debit reaches it.
    pub treasury: TreasurySettings,
    /// `budget.treasury.debit.cacheWriteMeter`, as the live debit reads it.
    pub cache_write_meter: bool,
    /// `adam_service`'s telemetry.
    pub telemetry: TelemetrySettings,
}

/// `identity.signedAgents`, resolved.
#[derive(Clone, Debug)]
pub struct SignedAgentsSettings {
    /// The audience a request signature must name.
    pub audience: String,
    /// the identity provider's seal keys, the first first.
    pub seal: Vec<adam_request_verify::cose::Key>,
    /// Public keys no record may carry.
    pub refused_keys: Vec<Vec<u8>>,
    /// The edge's Redis URL (holds a password).
    pub redis_url: SecretString,
    /// Whether it is a cluster.
    pub redis_cluster: bool,
    /// The CA of a `rediss://` server, read.
    pub redis_ca: Option<Vec<u8>>,
    /// The edge's key prefix.
    pub redis_prefix: String,
    /// The Redis timeout.
    pub redis_timeout: Duration,
    /// The whole signature check's budget.
    pub verify_timeout: Duration,
    /// The audience a prompt envelope must name.
    pub prompt_audience: String,
    /// The oldest an envelope may be, seconds.
    pub prompt_max_age_secs: i64,
    /// The workloads that may present another agent's envelope.
    pub any_agent_workloads: Vec<String>,
}

/// `limits`, resolved.
#[derive(Clone, Debug)]
pub struct LimitsSettings {
    /// The fixed window, seconds.
    pub window_secs: u64,
    /// The Redis URL (holds a password).
    pub redis_url: SecretString,
    /// Whether it is a cluster.
    pub redis_cluster: bool,
    /// The CA of a `rediss://` server, read.
    pub redis_ca: Option<Vec<u8>>,
    /// The key prefix.
    pub redis_prefix: String,
    /// The Redis timeout.
    pub redis_timeout: Duration,
    /// The limit of a model with no entry.
    pub default: Option<ModelLimitSection>,
    /// Each model's own limit.
    pub models: BTreeMap<String, ModelLimitSection>,
}

/// Where the responses are kept, resolved.
#[derive(Clone, Debug)]
pub enum ResponseStoreSettings {
    /// In this process.
    Memory,
    /// In Redis.
    Redis {
        /// The Redis URL (holds a password).
        url: SecretString,
        /// Whether it is a cluster.
        cluster: bool,
        /// The CA of a `rediss://` server, read.
        ca: Option<Vec<u8>>,
        /// The key prefix.
        prefix: String,
        /// The Redis timeout.
        timeout: Duration,
    },
}

/// `responses`, resolved.
#[derive(Clone, Debug)]
pub struct ResponsesSettings {
    /// Where the responses are kept.
    pub store: ResponseStoreSettings,
    /// The TTL of every key of a response.
    pub retention: Duration,
}

/// `files.store.s3`, resolved: the client's settings and the key prefix.
#[derive(Clone, Debug)]
pub struct FilesSettings {
    /// The bucket, the endpoint and the credential that reads it.
    pub s3: crate::s3::S3Settings,
    /// The key prefix before the account's segment: empty, or ending in `/`.
    pub prefix: String,
}

/// Everything `main` needs.
#[derive(Clone, Debug)]
pub struct Config {
    /// The address to bind (before the platform's `HOST`/`PORT`).
    pub listen: SocketAddr,
    /// Where the surfaces are served (`listen.basePath`).
    pub base_path: BasePath,
    /// Each surface's prefix under it (`surfaces`).
    pub surfaces: Surfaces,
    /// Whether an absent identity is refused.
    pub identity_mode: IdentityMode,
    /// What reads the edge's headers.
    pub edge: crate::identity::EdgeHeaders,
    /// The signed-agent path, when the file turns it on.
    pub signed_agents: Option<SignedAgentsSettings>,
    /// The per-model rate limits, when the file turns them on.
    pub limits: Option<LimitsSettings>,
    /// The store of the Responses API's state, when the file names one.
    pub responses: Option<ResponsesSettings>,
    /// The balance check's mode.
    pub budget_mode: BudgetMode,
    /// The cap on a person's metered calls in flight (`budget.maxInFlight`, ADR-AG-0004): `None` when it is off, because
    /// the budget is off or the file has no `limits` and so no Redis to count in.
    pub max_in_flight: Option<u64>,
    /// Where the balance is read; `None` leaves `enforce` with no source (every call a 503).
    pub treasury: Option<TreasurySettings>,
    /// The usage destination.
    pub usage: UsageDestination,
    /// `adam_service`'s telemetry: logs, spans, metrics, the usage record.
    pub telemetry: TelemetrySettings,
    /// The providers.
    pub providers: Vec<ProviderSettings>,
    /// The catalogue's models. A model that several providers serve has its first upstream here.
    pub models: Vec<ModelEntry>,
    /// The models that several providers serve, by id, with each upstream's weight (`models[].upstreams`).
    pub upstreams: BTreeMap<String, Vec<Upstream>>,
    /// The answer of `/.well-known/api-catalog` (ADR-0070), built from `catalog`.
    pub catalog: Catalog,
    /// The Responses WebSocket mode's limits (`responses.websocket`).
    pub websocket: crate::responses_ws::WebsocketSettings,
    /// How this replica runs background responses (`responses.background`).
    pub background: crate::background::BackgroundSettings,
    /// Where a person's files are read from (`files`), when the file names a store.
    pub files: Option<FilesSettings>,
    /// The limits of the speech doors (`speech`).
    pub speech: crate::transcriptions::SpeechSettings,
    /// A person's own model keys (`ownKeys`), when the file turns them on.
    pub own_keys: Option<crate::own_keys::config::OwnKeysSettings>,
    /// Shared projects (`projects`), when the file turns them on.
    pub projects: Option<crate::project::config::ProjectsSettings>,
    /// The limits of the speech synthesis door (`speech.synthesis`).
    pub synthesis: crate::synthesis::SynthesisSettings,
    /// The live dictation session's limits and timings (`speech.stream`).
    pub stream: crate::speech_stream::StreamSettings,
}

fn strings(values: Option<&Vec<String>>) -> Vec<String> {
    values.cloned().unwrap_or_else(|| vec!["text".to_owned()])
}

impl Config {
    /// From a loaded file, the settings of `adam-gateway reconcile` only (ADR-AG-0008). It resolves the S3 credential and the
    /// telemetry headers and nothing else, so a job that mounts no provider key still starts.
    ///
    /// # Errors
    /// Every key the rules refuse or whose secret cannot be read; no value is in a message.
    pub fn reconcile_from_file(
        loaded: &Loaded<FileConfig>,
    ) -> Result<ReconcileRun, Vec<FileError>> {
        let file = &loaded.config;
        let mut errors = Vec::new();
        let mut resolve =
            |key: String, reference: &SecretRef| match reference.resolve(&ProcessResolver) {
                Ok(value) => Some(value),
                Err(FileError::Secret { reason, .. }) => {
                    errors.push(FileError::Secret { key, reason });
                    None
                }
                Err(other) => {
                    errors.push(other);
                    None
                }
            };
        let Some(section) = &file.reconcile else {
            return Err(vec![FileError::rule(
                "reconcile",
                "the file has no `reconcile` section: there is nothing to run",
            )]);
        };
        let s3 = &section.s3;
        let access_key_id = resolve("reconcile.s3.accessKeyId".to_owned(), &s3.access_key_id);
        let secret_access_key = resolve(
            "reconcile.s3.secretAccessKey".to_owned(),
            &s3.secret_access_key,
        );
        let headers: Vec<_> = file
            .telemetry
            .otlp_headers
            .iter()
            .enumerate()
            .filter_map(|(index, header)| {
                resolve(
                    format!("telemetry.otlpHeaders[{index}].value"),
                    &header.value,
                )
                .map(|value| (header.name.clone(), value))
            })
            .collect();
        let treasury = file.budget.treasury_section();
        // The reconciler sends debits: with no debit on the gateway takes nothing down, and a resend would book what was
        // never meant to be taken.
        if !treasury
            .and_then(|t| t.debit.as_ref())
            .is_some_and(|d| d.enabled.unwrap_or(true))
        {
            errors.push(FileError::rule(
                "budget.treasury.debit",
                "`reconcile` needs the debit on: with none the gateway takes nothing down, and a resend would book what was never meant to be taken",
            ));
        }
        let (Some(access_key_id), Some(secret_access_key), Some(treasury)) =
            (access_key_id, secret_access_key, treasury)
        else {
            if treasury.is_none() {
                errors.push(FileError::rule(
                    "budget.treasury",
                    "`reconcile` sends to adam-treasury: set budget.treasury.url",
                ));
            }
            return Err(errors);
        };
        let region = s3.region.clone().unwrap_or_else(|| "us-east-1".to_owned());
        let offset = crate::reconcile::Partition::parse_offset(
            s3.partition_timezone.as_deref().unwrap_or("UTC"),
        );
        let Ok(offset) = offset else {
            return Err(errors);
        };
        if !errors.is_empty() {
            return Err(errors);
        }
        Ok(ReconcileRun {
            lookback_days: section
                .lookback_days
                .unwrap_or(crate::reconcile::DEFAULT_LOOKBACK_DAYS),
            settle_minutes: section
                .settle_minutes
                .unwrap_or(crate::reconcile::DEFAULT_SETTLE_MINUTES),
            intake_window_days: section
                .intake_window_days
                .unwrap_or(crate::reconcile::DEFAULT_INTAKE_WINDOW_DAYS),
            partition: crate::reconcile::Partition {
                prefix: s3.prefix.clone().unwrap_or_default(),
                format: s3
                    .partition_format
                    .clone()
                    .unwrap_or_else(|| crate::reconcile::DEFAULT_PARTITION_FORMAT.to_owned()),
                offset,
                file_prefix: s3.file_prefix.clone().unwrap_or_default(),
            },
            s3: crate::s3::S3Settings {
                endpoint: s3
                    .endpoint
                    .clone()
                    .unwrap_or_else(|| format!("https://s3.{region}.amazonaws.com")),
                region,
                bucket: s3.bucket.clone(),
                path_style: s3.path_style.unwrap_or(true),
                access_key_id,
                secret_access_key,
                timeout: Duration::from_secs(s3.timeout_secs.unwrap_or(60)),
            },
            treasury: TreasurySettings {
                url: treasury.url.clone(),
                timeout: treasury.timeout_ms.map_or(
                    crate::budget_treasury::DEFAULT_TIMEOUT,
                    Duration::from_millis,
                ),
                debit: None,
                outbox: None,
            },
            cache_write_meter: treasury
                .debit
                .as_ref()
                .and_then(|d| d.cache_write_meter)
                .unwrap_or(false),
            telemetry: TelemetrySettings {
                log_format: file.telemetry.log_format.map(|f| match f {
                    LogFormatSetting::Text => "text".to_owned(),
                    LogFormatSetting::Json => "json".to_owned(),
                }),
                log_filter: file.telemetry.log_filter.clone(),
                otlp_endpoint: file.telemetry.otlp_endpoint.clone(),
                otlp_headers: headers,
            },
        })
    }

    /// From a loaded file: resolves every secret (all errors together).
    ///
    /// # Errors
    /// Every key the rules refuse or whose file cannot be read; no value is in a message.
    pub fn from_file(loaded: &Loaded<FileConfig>) -> Result<Self, Vec<FileError>> {
        let file = &loaded.config;
        let mut errors = Vec::new();
        let mut resolve =
            |key: String, reference: &SecretRef| match reference.resolve(&ProcessResolver) {
                Ok(value) => Some(value),
                Err(FileError::Secret { reason, .. }) => {
                    errors.push(FileError::Secret { key, reason });
                    None
                }
                Err(other) => {
                    errors.push(other);
                    None
                }
            };
        let mut late_errors = Vec::new();
        let providers: Vec<_> = file
            .providers
            .iter()
            .enumerate()
            .map(|(index, provider)| {
                let key = provider
                    .api_key
                    .as_ref()
                    .and_then(|r| resolve(format!("providers[{index}].apiKey"), r));
                let vertex = provider.vertex.as_ref().and_then(|section| {
                    let at = format!("providers[{index}].vertex.credentials");
                    let text = resolve(at.clone(), &section.credentials)?;
                    match crate::provider_vertex::ServiceAccount::from_json(text.expose()) {
                        Ok(account) => Some(VertexProvider {
                            settings: crate::provider_vertex::VertexSettings {
                                project: section.project.clone(),
                                region: section.region.clone(),
                                anthropic_version: section
                                    .anthropic_version
                                    .clone()
                                    .unwrap_or_else(|| {
                                        crate::provider_vertex::DEFAULT_ANTHROPIC_VERSION.to_owned()
                                    }),
                            },
                            account: std::sync::Arc::new(account),
                        }),
                        Err(reason) => {
                            late_errors.push(FileError::Secret {
                                key: at,
                                reason: format!("{}: {reason}", section.credentials),
                            });
                            None
                        }
                    }
                });
                ProviderSettings {
                    id: provider.id.clone(),
                    base_url: provider.base_url.clone().unwrap_or_else(|| {
                        provider.vertex.as_ref().map_or_else(String::new, |v| {
                            crate::provider_vertex::default_base_url(&v.region)
                        })
                    }),
                    vertex,
                    files: provider.files.map(|mode| ProviderFiles {
                        mode,
                        images: provider.image_formats.as_deref().map_or_else(
                            || accepted_by(provider.upstream_wire.unwrap_or_default()),
                            ImageFormats::of,
                        ),
                    }),
                    wires: provider.wires.clone(),
                    key,
                    genai_name: provider
                        .genai_name
                        .clone()
                        .unwrap_or_else(|| "openai".to_owned()),
                    read_timeout: Duration::from_secs(provider.read_timeout_secs.unwrap_or(900)),
                    max_concurrent: provider.max_concurrent,
                    busy_retry_after_secs: provider
                        .busy_retry_after_secs
                        .unwrap_or(crate::in_flight::DEFAULT_BUSY_RETRY_AFTER_SECS),
                    transport: provider.transport.unwrap_or_default(),
                    supports: provider.supports.clone(),
                    keeps_responses: provider.keeps_responses.unwrap_or(true),
                    upstream_wire: provider.upstream_wire.unwrap_or_default(),
                    gemini: GeminiSettings {
                        thinking: provider
                            .gemini
                            .as_ref()
                            .and_then(|g| g.thinking)
                            .unwrap_or_default(),
                    },
                    anthropic: {
                        let section = provider.anthropic.as_ref();
                        let default = AnthropicSettings::default();
                        AnthropicSettings {
                            version: section
                                .and_then(|a| a.version.clone())
                                .unwrap_or(default.version),
                            auth: section.and_then(|a| a.auth).unwrap_or_default(),
                            default_max_tokens: section
                                .and_then(|a| a.default_max_tokens)
                                .unwrap_or(default.default_max_tokens),
                            thinking: section.and_then(|a| a.thinking).unwrap_or_default(),
                        }
                    },
                    bedrock: {
                        let section = provider.bedrock.as_ref();
                        let default = BedrockSettings::default();
                        BedrockSettings {
                            region: section.map_or(default.region, |b| b.region.clone()),
                            anthropic_version: section
                                .and_then(|b| b.anthropic_version.clone())
                                .unwrap_or(default.anthropic_version),
                            default_max_tokens: section
                                .and_then(|b| b.default_max_tokens)
                                .unwrap_or(default.default_max_tokens),
                            thinking: section.and_then(|b| b.thinking).unwrap_or_default(),
                        }
                    },
                    chat: {
                        let section = provider.chat.as_ref();
                        ChatFlavour {
                            reasoning: section.and_then(|c| c.reasoning_param).unwrap_or_default(),
                            max_tokens: section
                                .and_then(|c| c.max_tokens_param)
                                .unwrap_or_default(),
                            include_usage: section.and_then(|c| c.include_usage).unwrap_or(true),
                        }
                    },
                }
            })
            .collect();
        let headers: Vec<_> = file
            .telemetry
            .otlp_headers
            .iter()
            .enumerate()
            .filter_map(|(index, header)| {
                resolve(
                    format!("telemetry.otlpHeaders[{index}].value"),
                    &header.value,
                )
                .map(|value| (header.name.clone(), value))
            })
            .collect();
        let treasury = file
            .budget
            .treasury_section()
            .map(|section| TreasurySettings {
                url: section.url.clone(),
                timeout: section.timeout_ms.map_or(
                    crate::budget_treasury::DEFAULT_TIMEOUT,
                    Duration::from_millis,
                ),
                debit: section
                    .debit
                    .as_ref()
                    .filter(|d| d.enabled.unwrap_or(true))
                    .map(|d| {
                        let defaults = crate::debit::DebitSettings::default();
                        crate::debit::DebitSettings {
                            queue_capacity: d.queue_capacity.map_or(defaults.queue_capacity, |v| {
                                usize::try_from(v).unwrap_or(defaults.queue_capacity)
                            }),
                            concurrency: d.concurrency.map_or(defaults.concurrency, |v| {
                                usize::try_from(v).unwrap_or(defaults.concurrency)
                            }),
                            initial_backoff: d
                                .initial_backoff_ms
                                .map_or(defaults.initial_backoff, Duration::from_millis),
                            max_backoff: d
                                .max_backoff_ms
                                .map_or(defaults.max_backoff, Duration::from_millis),
                            flush_timeout: d
                                .flush_secs
                                .map_or(defaults.flush_timeout, Duration::from_secs),
                            cache_write_meter: d.cache_write_meter.unwrap_or(false),
                        }
                    }),
                outbox: section
                    .debit
                    .as_ref()
                    .filter(|d| d.enabled.unwrap_or(true))
                    .and_then(|d| {
                        let outbox = d.outbox.as_ref();
                        if outbox.is_some_and(|o| !o.on()) {
                            return None;
                        }
                        // The outbox lives in the response store's Redis; without it there is none.
                        file.responses.store.as_ref()?.redis.as_ref()?;
                        let days = outbox
                            .and_then(|o| o.park_days)
                            .unwrap_or(crate::debit_outbox::DEFAULT_PARK_DAYS);
                        Some(crate::debit_outbox::OutboxSettings {
                            park: Duration::from_secs(days.saturating_mul(24 * 60 * 60)),
                            prefix: outbox
                                .and_then(|o| o.key_prefix.clone())
                                .unwrap_or_else(|| crate::debit_outbox::DEFAULT_PREFIX.to_owned()),
                        })
                    }),
            });
        let signed_agents = file.identity.signed_agents.as_ref().and_then(|section| {
            let key = "identity.signedAgents";
            let redis_url = resolve(format!("{key}.redis.url"), &section.redis.url);
            let redis_ca = match &section.redis.ca_file {
                None => Some(None),
                Some(path) => match std::fs::read(path) {
                    Ok(pem) => Some(Some(pem)),
                    Err(_) => {
                        late_errors.push(FileError::rule(
                            format!("{key}.redis.caFile"),
                            "cannot be read",
                        ));
                        None
                    }
                },
            };
            let keys = |hexes: &[String]| -> Vec<Vec<u8>> {
                hexes.iter().filter_map(|h| hex::decode(h).ok()).collect()
            };
            Some(SignedAgentsSettings {
                audience: section.audience.clone(),
                seal: keys(&section.seal.public_keys_hex)
                    .into_iter()
                    .map(|public| adam_request_verify::cose::Key {
                        ed25519: true,
                        public,
                    })
                    .collect(),
                refused_keys: keys(&section.seal.refuse_public_keys_hex),
                redis_url: redis_url?,
                redis_cluster: section.redis.mode == RedisMode::Cluster,
                redis_ca: redis_ca?,
                redis_prefix: section.redis.key_prefix.clone(),
                redis_timeout: Duration::from_millis(section.redis.timeout_ms.unwrap_or(150)),
                verify_timeout: Duration::from_millis(section.verify_timeout_ms.unwrap_or(1000)),
                prompt_audience: section.prompt.audience.clone(),
                prompt_max_age_secs: i64::try_from(
                    section
                        .prompt
                        .max_age_secs
                        .unwrap_or(DEFAULT_PROMPT_AGE_SECS),
                )
                .unwrap_or(i64::MAX),
                any_agent_workloads: section
                    .prompt
                    .any_agent_workloads
                    .clone()
                    .unwrap_or_else(|| vec!["orchestrator".to_owned()]),
            })
        });
        let limits = file.limits.as_ref().and_then(|section| {
            let key = "limits";
            let redis_url = resolve(format!("{key}.redis.url"), &section.redis.url);
            let redis_ca = match &section.redis.ca_file {
                None => Some(None),
                Some(path) => match std::fs::read(path) {
                    Ok(pem) => Some(Some(pem)),
                    Err(_) => {
                        late_errors.push(FileError::rule(
                            format!("{key}.redis.caFile"),
                            "cannot be read",
                        ));
                        None
                    }
                },
            };
            Some(LimitsSettings {
                window_secs: section.window_secs.unwrap_or(60),
                redis_url: redis_url?,
                redis_cluster: section.redis.mode == RedisMode::Cluster,
                redis_ca: redis_ca?,
                redis_prefix: section.redis.key_prefix.clone(),
                redis_timeout: Duration::from_millis(section.redis.timeout_ms.unwrap_or(150)),
                default: section.default,
                models: section.models.clone(),
            })
        });
        let responses = Some(&file.responses).and_then(|section| {
            let key = "responses.store.redis";
            let retention = section
                .retention
                .as_deref()
                .map_or(Ok(crate::store::DEFAULT_RETENTION), parse_retention)
                .ok()?;
            let store = section.store.as_ref()?;
            let store = match (&store.memory, &store.redis) {
                (Some(_), None) => ResponseStoreSettings::Memory,
                (None, Some(redis)) => {
                    let url = resolve(format!("{key}.url"), &redis.url);
                    let ca = match &redis.ca_file {
                        None => Some(None),
                        Some(path) => match std::fs::read(path) {
                            Ok(pem) => Some(Some(pem)),
                            Err(_) => {
                                late_errors.push(FileError::rule(
                                    format!("{key}.caFile"),
                                    "cannot be read",
                                ));
                                None
                            }
                        },
                    };
                    ResponseStoreSettings::Redis {
                        url: url?,
                        cluster: redis.mode == RedisMode::Cluster,
                        ca: ca?,
                        prefix: redis.key_prefix.clone(),
                        timeout: Duration::from_millis(redis.timeout_ms.unwrap_or(150)),
                    }
                }
                _ => return None,
            };
            Some(ResponsesSettings { store, retention })
        });
        let files = file.files.as_ref().and_then(|section| {
            let s3 = &section.store.s3;
            let access_key_id = resolve("files.store.s3.accessKeyId".to_owned(), &s3.access_key_id);
            let secret_access_key = resolve(
                "files.store.s3.secretAccessKey".to_owned(),
                &s3.secret_access_key,
            );
            let region = s3.region.clone().unwrap_or_else(|| "us-east-1".to_owned());
            Some(FilesSettings {
                s3: crate::s3::S3Settings {
                    endpoint: s3
                        .endpoint
                        .clone()
                        .unwrap_or_else(|| format!("https://s3.{region}.amazonaws.com")),
                    region,
                    bucket: s3.bucket.clone(),
                    path_style: s3.path_style.unwrap_or(true),
                    access_key_id: access_key_id?,
                    secret_access_key: secret_access_key?,
                    timeout: Duration::from_secs(s3.timeout_secs.unwrap_or(30)),
                },
                prefix: s3
                    .prefix
                    .clone()
                    .unwrap_or_else(|| crate::file_source_s3::DEFAULT_PREFIX.to_owned()),
            })
        });
        errors.extend(late_errors);
        // The providers whose calls take a file, read natively or as text.
        let reads_files: BTreeSet<&str> = file
            .providers
            .iter()
            .filter(|p| matches!(p.files, Some(FilesMode::Native | FilesMode::Extract)))
            .map(|p| p.id.as_str())
            .collect();
        let base_path =
            BasePath::parse(file.listen.base_path.as_deref().unwrap_or("/")).unwrap_or_default();
        let own_keys = crate::own_keys::config::resolve(file, &mut errors);
        let projects = crate::project::config::resolve(file, &mut errors);
        let catalog = match base_path.catalog(&file.catalog).build() {
            Ok(catalog) => Some(catalog),
            Err(faults) => {
                errors.extend(faults);
                None
            }
        };
        let Some(catalog) = catalog else {
            return Err(errors);
        };
        if !errors.is_empty() {
            return Err(errors);
        }
        let host = file
            .listen
            .host
            .clone()
            .unwrap_or_else(|| "0.0.0.0".to_owned());
        let port = file.listen.port.unwrap_or(DEFAULT_PORT);
        let Ok(listen) = format!("{host}:{port}").parse::<SocketAddr>() else {
            return Err(vec![FileError::rule(
                "listen.host",
                "expected an IP address",
            )]);
        };
        let header = |name: Option<&String>, default: &'static str| {
            HeaderName::try_from(
                name.map_or_else(|| default.to_owned(), |n| n.to_ascii_lowercase()),
            )
        };
        let (Ok(verified), Ok(account), Ok(client)) = (
            header(
                file.identity.verified_header.as_ref(),
                crate::identity::DEFAULT_VERIFIED,
            ),
            header(
                file.identity.account_header.as_ref(),
                crate::identity::DEFAULT_ACCOUNT,
            ),
            header(
                file.identity.client_header.as_ref(),
                crate::identity::DEFAULT_CLIENT,
            ),
        ) else {
            return Err(vec![FileError::rule("identity", "not a valid header name")]);
        };
        Ok(Self {
            listen,
            base_path,
            surfaces: file.surfaces.surfaces(),
            identity_mode: file.identity.mode,
            edge: crate::identity::EdgeHeaders::new(
                verified,
                file.identity
                    .verified_value
                    .clone()
                    .unwrap_or_else(|| crate::identity::DEFAULT_VERIFIED_VALUE.to_owned()),
                account,
                Some(client),
            ),
            signed_agents,
            own_keys,
            projects,
            limits,
            responses,
            budget_mode: match BudgetModeSetting::parse(file.budget.mode.as_deref())
                .unwrap_or_default()
            {
                BudgetModeSetting::Off => BudgetMode::Off,
                BudgetModeSetting::Enforce => BudgetMode::Enforce,
            },
            max_in_flight: (BudgetModeSetting::parse(file.budget.mode.as_deref())
                == Ok(BudgetModeSetting::Enforce)
                && file.limits.is_some())
            .then(|| {
                file.budget
                    .max_in_flight
                    .unwrap_or(crate::in_flight::DEFAULT_MAX_IN_FLIGHT)
            }),
            treasury,
            usage: match (&file.usage.sink, &file.usage.file) {
                (UsageSinkSetting::File, Some(path)) => UsageDestination::File(path.clone()),
                _ => UsageDestination::Otel,
            },
            telemetry: TelemetrySettings {
                log_format: file.telemetry.log_format.map(|f| match f {
                    LogFormatSetting::Text => "text".to_owned(),
                    LogFormatSetting::Json => "json".to_owned(),
                }),
                log_filter: file.telemetry.log_filter.clone(),
                otlp_endpoint: file.telemetry.otlp_endpoint.clone(),
                otlp_headers: headers,
            },
            catalog,
            stream: file.speech.stream.settings(),
            synthesis: file.speech.synthesis.settings(),
            speech: crate::transcriptions::SpeechSettings {
                max_seconds: file
                    .speech
                    .transcription
                    .max_seconds
                    .unwrap_or(crate::transcriptions::DEFAULT_MAX_SECONDS),
                max_body_bytes: file
                    .speech
                    .transcription
                    .max_body_bytes
                    .and_then(|bytes| usize::try_from(bytes).ok())
                    .unwrap_or(crate::transcriptions::DEFAULT_MAX_BODY_BYTES),
            },
            websocket: file.responses.websocket.settings(),
            background: file.responses.background.settings(),
            files,
            providers,
            models: file
                .models
                .iter()
                .map(|m| ModelEntry {
                    id: m.id.clone(),
                    name: m.name.clone().unwrap_or_else(|| m.id.clone()),
                    provider: m.upstreams().swap_remove(0).provider,
                    provider_model: m.upstreams().swap_remove(0).provider_model,
                    created: m.created.unwrap_or(0),
                    context_length: m.context_length,
                    input_modalities: {
                        let mut modalities = if m.kind == Some(ModelKind::Transcription) {
                            m.input_modalities
                                .clone()
                                .unwrap_or_else(|| vec!["audio".to_owned()])
                        } else {
                            strings(m.input_modalities.as_ref())
                        };
                        // `GET /models` lists `file` for a model whose every route reads files (ADR-AG-0009, decision 8).
                        let upstreams = m.upstreams();
                        if upstreams
                            .iter()
                            .all(|u| reads_files.contains(u.provider.as_str()))
                            && !modalities.iter().any(|x| x == "file")
                        {
                            modalities.push("file".to_owned());
                        }
                        modalities
                    },
                    output_modalities: if m.kind == Some(ModelKind::Speech) {
                        m.output_modalities
                            .clone()
                            .unwrap_or_else(|| vec!["audio".to_owned()])
                    } else {
                        strings(m.output_modalities.as_ref())
                    },
                    supported_parameters: m.supported_parameters.clone(),
                    top_provider_context_length: m
                        .top_provider_context_length
                        .unwrap_or(m.context_length),
                    max_completion_tokens: m.max_completion_tokens,
                    price: {
                        let p = m.display_pricing.unwrap_or_default();
                        DisplayPrice {
                            input: p.input_nano_per_million,
                            cached_input: p
                                .cached_input_nano_per_million
                                .unwrap_or(p.input_nano_per_million),
                            output: p.output_nano_per_million,
                            request: p.request_nano_usd,
                            image: p.image_nano_usd,
                            web_search: p.web_search_nano_usd,
                            internal_reasoning: p.internal_reasoning_nano_per_million,
                            input_cache_write: p.input_cache_write_nano_per_million,
                        }
                    },
                    extras: ModelExtras {
                        kind: m.kind.unwrap_or_default(),
                        voices: m.voices.clone(),
                        default_voice: m.default_voice.clone(),
                        description: m.description.clone().unwrap_or_default(),
                        canonical_slug: m.canonical_slug.clone(),
                        hugging_face_id: m.hugging_face_id.clone(),
                        modality: m.modality.clone(),
                        tokenizer: m.tokenizer.clone(),
                        instruct_type: m.instruct_type.clone(),
                        is_moderated: m.is_moderated.unwrap_or(false),
                        per_request_limits: m.per_request_limits.map(|l| RequestLimits {
                            prompt_tokens: l.prompt_tokens,
                            completion_tokens: l.completion_tokens,
                        }),
                        default_parameters: m.default_parameters.clone(),
                        reasoning: m.reasoning.as_ref().map(|r| Reasoning {
                            mandatory: r.mandatory.unwrap_or(false),
                            default_enabled: r.default_enabled,
                            supported_efforts: if r.budgets.is_empty() {
                                r.supported_efforts.clone()
                            } else {
                                efforts_of_budgets(r)
                            },
                            default_effort: r.default_effort.clone(),
                            budgets: REASONING_EFFORTS
                                .iter()
                                .filter_map(|effort| {
                                    r.budgets
                                        .get(*effort)
                                        .map(|tokens| ((*effort).to_owned(), *tokens))
                                })
                                .collect(),
                        }),
                        count_tokenizer: m.count_tokenizer,
                        expiration_date: m.expiration_date.clone(),
                        knowledge_cutoff: m.knowledge_cutoff.clone(),
                        is_open_weight: m.is_open_weight.unwrap_or(false),
                    },
                    // The file's models are charged. Nothing in the file, a header or a body can say otherwise.
                    billing: crate::catalogue::Billing::Priced,
                })
                .collect(),
            upstreams: file
                .models
                .iter()
                .filter(|m| !m.upstreams.is_empty())
                .map(|m| (m.id.clone(), m.upstreams()))
                .collect(),
        })
    }
}

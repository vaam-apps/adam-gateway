//! Another's model gateway (ADR-0058). Its front doors are OpenAI's Responses wire (`POST /v1/responses`), answered as SSE
//! or as the compact CBOR stream, and Anthropic's Messages wire (`POST /anthropic/v1/messages`, [`messages`]), translated to
//! the same Responses request at the gateway's edge. A third, **legacy** one is OpenAI's Chat Completions wire
//! (`POST /openai/v1/chat/completions`, [`completions`]), for old clients; the Responses API is its successor. Behind it, one internal event stream comes from each provider wire: OpenAI Responses (over
//! SSE or WebSocket, [`provider`], [`provider_ws`]), Chat Completions for the OpenAI-compatible providers ([`provider_chat`]),
//! Anthropic Messages ([`provider_anthropic`]), Anthropic on Amazon Bedrock ([`provider_bedrock`]), Anthropic on Vertex AI
//! ([`provider_vertex`]) and Gemini ([`provider_gemini`]). It serves the rich model list, reads each
//! call's token usage, cache writes included, and emits the usage facts; it prices nothing (the OpenTelemetry Collector
//! does). The balance check asks adam-treasury's `getAllowed` ([`budget_treasury`]) when the file names adam-treasury; without
//! it an enforced budget answers 503 `budget_unavailable`. With `budget.treasury.debit` it also hands adam-treasury each metered
//! call's tokens after the answer ([`debit`]), so the balance goes down.
//!
//! The ports, one module each, each with its first adapter and a fake in [`testkit`]:
//!
//! | Port | Module | First adapter |
//! |---|---|---|
//! | `ModelProvider` | [`provider`] | `OpenAiCompatible`, a bearer key from a mounted file |
//! | `Catalogue` | [`catalogue`] | `ConfigCatalogue`, from the configuration file: the only adapter today. A database adapter is planned (ADR-AG-0010, proposed) |
//! | `UsageSink` | [`usage`] | `JsonLinesSink`, a file a collector tails |
//! | `BudgetSource` | [`budget`] | `TreasuryBudget` ([`budget_treasury`], adam-treasury's `getAllowed`); `Unwired` when no source is named |
//! | `CallerIdentity` | [`identity`] | `TrustedHeaders`, set by the edge verifier |
//! | `RateStore` | [`limits`] | `RedisStore` of `adam-request-verify`, fixed windows in Redis (`limits`) |
//! | `InFlightStore` | [`in_flight`] | `RedisInFlight`, a lease set per person in the Redis of `limits` (`budget.maxInFlight`, ADR-AG-0004); a second set per provider (`providers[].maxConcurrent`, ADR-AG-NNNN, proposed) |
//! | `ResponseStore` | [`store`] | `RedisResponseStore` (`responses.store.redis`) and `MemoryResponseStore` (ADR-AG-0001) |
//! | `DocumentText` | [`document`] | `PlainText`; `NoDocumentText` refuses every call. [`files`] checks an `input_file` first (ADR-AG-0009). Nothing in the request path calls them yet |
//! | `FileSource` | [`file_source`] | `NoFileSource` refuses every call; the S3 adapter comes with the wiring. A file id is read for the caller's account only |
//! | `Transcriber` | [`transcribe`] | `OpenAiAudio` ([`provider_openai_audio`], `POST {baseUrl}/audio/transcriptions`) and `WhisperCpp` ([`provider_whispercpp`], `POST {baseUrl}/inference`); the door is [`transcriptions`], billed per audio second |
//! | `Synthesizer` | [`synthesize`] | `OpenAiSpeech` ([`provider_openai_speech`], `POST {baseUrl}/audio/speech`); the door is [`synthesis`], billed per input character |
//!
//! Identity comes from the edge in front (`x-edge-*`), or, with `identity.signedAgents`, from a cloud agent's signed call
//! that the gateway checks itself with the edge's verifier and bills to the person whose device signed the prompt the call carries
//! ([`signed_agents`]). The gateway reads no environment variable: everything comes from one YAML file (ADR-0053). It holds no credential for adam-treasury either:
//! adam-treasury runs in its headers mode, and the gateway forwards the caller's edge identity.

pub mod anthropic;
pub mod api;
pub mod audio;
pub mod background;
pub mod billing_id;
pub mod budget;
pub mod budget_treasury;
pub mod catalogue;
pub mod chat;
pub mod compact;
pub mod compaction;
pub mod completions;
pub mod config;
pub mod context;
pub mod crypto;
pub mod debit;
pub mod debit_outbox;
pub mod document;
pub mod document_pdf;
pub mod error;
pub mod event;
pub mod eventstream;
pub mod file_cache;
pub mod file_source;
pub mod file_source_s3;
pub mod files;
pub mod gemini;
pub mod identity;
pub mod image_convert;
pub mod in_flight;
pub mod input_files;
pub mod input_tokens;
pub mod limits;
pub mod matrix;
pub mod messages;
pub mod multipart;
pub mod own_keys;
pub mod project;
pub mod provider;
pub mod provider_anthropic;
pub mod provider_bedrock;
pub mod provider_chat;
pub mod provider_deepinfra;
pub mod provider_fireworks;
pub mod provider_gemini;
pub mod provider_mistral;
pub mod provider_openai_audio;
pub mod provider_openai_speech;
pub mod provider_openrouter;
pub mod provider_together;
pub mod provider_vertex;
pub mod provider_whispercpp;
pub mod provider_ws;
pub mod reconcile;
pub mod redis_store;
pub mod responses;
pub mod responses_ws;
pub mod routing;
pub mod s3;
pub mod signed_agents;
pub mod signed_refusal;
pub mod speech_opus;
pub mod speech_segment;
pub mod speech_stream;
pub mod speech_wire;
pub mod sse;
pub mod store;
pub mod synthesis;
pub mod synthesize;
pub mod telemetry;
pub mod testkit;
pub mod tokens;
pub mod transcribe;
pub mod transcriptions;
pub mod upstream_failure;
pub mod usage;
pub mod wire;

pub use api::{Gateway, router};

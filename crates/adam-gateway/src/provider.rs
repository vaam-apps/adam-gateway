//! The provider port (ADR-0058): something that answers a model call on a wire. The first adapter,
//! [`OpenAiCompatible`], serves any endpoint that speaks `/responses` (DeepInfra, a llama.cpp
//! server, vLLM) by passing the call through over SSE. [`crate::provider_ws::OpenAiWebSocket`] serves the
//! Responses WebSocket mode. Both hand the gateway the same [`Chunk`] stream (`event.rs`).

use std::time::Duration;

use async_trait::async_trait;
use axum::http::{HeaderName, HeaderValue};
use bytes::Bytes;
use futures_util::stream::BoxStream;
use futures_util::{Stream, StreamExt as _};

use crate::event::{Chunk, decode_responses};
use crate::sse::SseReader;
use crate::wire::Wire;

/// How a provider is reached, as the configuration says (`providers[].transport`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TransportMode {
    /// Server-sent events over HTTP. The default, and what every provider speaks.
    #[default]
    Sse,
    /// The Responses WebSocket mode. A refused upgrade fails the call.
    Websocket,
    /// WebSocket, and only when the upgrade is refused (before anything is sent), SSE.
    WebsocketThenSse,
}

/// The wire a provider speaks upstream (`providers[].upstreamWire`). The front door is always the caller's
/// wire; the gateway translates at its edge, never between two provider wires.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamWire {
    /// OpenAI's Responses API, passed through.
    #[default]
    Responses,
    /// Chat Completions (`POST {baseUrl}/chat/completions`) on a self-hosted server (llama.cpp, vLLM), translated from
    /// and to Responses, with the differences in the provider's `chat` block.
    ChatCompletions,
    /// DeepInfra's Chat Completions, through its own adapter (ADR-AG-0005).
    #[serde(rename = "deepinfra")]
    DeepInfra,
    /// OpenRouter's Chat Completions, through its own adapter (ADR-AG-0005).
    #[serde(rename = "openrouter")]
    OpenRouter,
    /// Fireworks AI's Chat Completions, through its own adapter (ADR-AG-0005).
    Fireworks,
    /// Together AI's Chat Completions, through its own adapter (ADR-AG-0005).
    Together,
    /// Mistral AI's Chat Completions, through its own adapter (ADR-AG-0005).
    Mistral,
    /// Anthropic's Messages API (`POST {baseUrl}/messages`), translated from and to Responses.
    AnthropicMessages,
    /// Gemini's native `streamGenerateContent`, translated from and to Responses.
    GeminiGenerateContent,
    /// Anthropic's Messages on Amazon Bedrock (`POST {baseUrl}/model/{modelId}/invoke-with-response-stream`, AWS's
    /// event-stream framing), translated from and to Responses.
    AnthropicBedrock,
    /// Anthropic's Messages API on Google Cloud Vertex AI (`…/publishers/anthropic/models/{model}:streamRawPredict`), the same
    /// translation as [`UpstreamWire::AnthropicMessages`] over Vertex's URL, body version and OAuth2 token.
    AnthropicVertex,
    /// Speech to text through the file API that OpenAI, DeepInfra, Groq and whisper.cpp's OpenAI-compatible server speak:
    /// `POST {baseUrl}/audio/transcriptions`, multipart (`provider_openai_audio.rs`). Only with `wires: [transcriptions]`.
    OpenaiTranscriptions,
    /// Speech to text on whisper.cpp's own server: `POST {baseUrl}/inference`, multipart (`provider_whispercpp.rs`). Only
    /// with `wires: [transcriptions]`.
    WhisperCpp,
    /// Text to speech through the API that OpenAI, DeepInfra and several self-hosted servers speak:
    /// `POST {baseUrl}/audio/speech`, JSON in, audio out (`provider_openai_speech.rs`). Only with `wires: [speech]`.
    OpenaiSpeech,
}

impl UpstreamWire {
    /// Whether this is a speech-to-text wire, served by a `Transcriber` and not by a `ModelProvider`.
    #[must_use]
    pub fn is_transcription(self) -> bool {
        matches!(self, Self::OpenaiTranscriptions | Self::WhisperCpp)
    }

    /// Whether this is a text-to-speech wire, served by a `Synthesizer` and not by a `ModelProvider`.
    #[must_use]
    pub fn is_synthesis(self) -> bool {
        matches!(self, Self::OpenaiSpeech)
    }

    /// Whether this is a speech wire of either direction: no text model is served by it.
    #[must_use]
    pub fn is_speech(self) -> bool {
        self.is_transcription() || self.is_synthesis()
    }
}

/// An optional Responses endpoint a Responses upstream may implement (ADR-AG-0001, decision 11). A provider names the
/// ones it serves in `providers[].supports`; without it the gateway emulates or refuses that endpoint.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    serde::Deserialize,
    serde::Serialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ResponsesEndpoint {
    /// `POST {baseUrl}/responses/input_tokens`.
    InputTokens,
    /// `POST {baseUrl}/responses/compact`.
    Compact,
}

impl ResponsesEndpoint {
    /// The path below `{baseUrl}/responses`.
    #[must_use]
    pub fn suffix(self) -> &'static str {
        match self {
            Self::InputTokens => "/input_tokens",
            Self::Compact => "/compact",
        }
    }
}

/// The transport that answered a call. A metric label (`another.llm.upstream.transport`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpstreamTransport {
    /// Server-sent events.
    Sse,
    /// A WebSocket.
    WebSocket,
}

impl UpstreamTransport {
    /// The label value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sse => "sse",
            Self::WebSocket => "websocket",
        }
    }
}

/// What goes upstream: the body (the model name already the provider's) and the few request headers
/// worth keeping. Never the caller's `Authorization`, never an identity header.
#[derive(Clone, Debug)]
pub struct UpstreamRequest {
    /// The JSON body.
    pub body: Bytes,
    /// Request headers to forward, already filtered.
    pub headers: Vec<(HeaderName, HeaderValue)>,
    /// `None` for a create (`{baseUrl}/responses`); else the optional endpoint the call is for, which only a provider
    /// whose [`ModelProvider::supports`] says so is sent.
    pub endpoint: Option<ResponsesEndpoint>,
}

/// What came back.
pub struct UpstreamResponse {
    /// The provider's status, passed to the caller as it is.
    pub status: u16,
    /// The provider's `content-type`.
    pub content_type: Option<String>,
    /// The transport that answered.
    pub transport: UpstreamTransport,
    /// The provider's `Retry-After`, in whole seconds, when it sent a number. Only the adapters that serve a person's own key
    /// read it: it is the one header of a provider's answer that passes on (`429 provider_limited`).
    pub retry_after: Option<u64>,
    /// Whether a count the provider gave could not be read and the adapter cleaned it into a small number. Inside the gateway only: a
    /// call on a person's own key reads it as no count. It is `false` for every adapter that does not say.
    pub unreadable_usage: bool,
    /// The body.
    pub body: UpstreamBody,
}

/// The seconds of a `Retry-After` header that holds a whole number of them, at most a day. Anything else is `None`: a date, or
/// words, are the provider's, and are not passed on.
#[must_use]
pub fn retry_after_seconds(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(|seconds| seconds.min(86_400))
}

/// A body is whole, or a stream that is forwarded as it arrives.
pub enum UpstreamBody {
    /// A JSON answer, an error body, anything that is not a stream of events.
    Full(Bytes),
    /// A streamed answer, never buffered: [`Chunk`]s as they arrive, whatever the transport.
    Stream(BoxStream<'static, Result<Chunk, ProviderError>>),
}

/// An upstream's answer to a token count: its status and a JSON body, already in OpenAI's shape (the count object
/// `{"object":"response.input_tokens","input_tokens":N}` on success, OpenAI's error shape otherwise).
#[derive(Clone, Debug)]
pub struct CountAnswer {
    /// The provider's status, passed to the caller as it is.
    pub status: u16,
    /// The body.
    pub body: Bytes,
}

/// A provider could not answer. Names no value (a URL, a key, a body).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProviderError {
    /// It did not answer in time.
    #[error("the provider timed out")]
    Timeout,
    /// The connection could not be made.
    #[error("the provider is unreachable")]
    Unreachable,
    /// The answer stopped in the middle.
    #[error("the provider's answer was cut off")]
    Interrupted,
    /// The request has something the provider's wire cannot carry (a hosted tool, server-held state on a
    /// Chat Completions provider). The caller's fault: a `400` naming what.
    #[error("the provider's wire cannot carry the request")]
    Unsupported(&'static str),
    /// A WebSocket provider did not accept the upgrade (any HTTP answer but `101`). Nothing was sent.
    #[error("the provider refused the WebSocket upgrade")]
    UpgradeRefused,
}

/// How a provider is named in telemetry. Taken from the configuration, never from a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderTarget {
    /// `gen_ai.provider.name`: the telemetry format flavour the provider speaks (`openai` for an
    /// OpenAI-compatible endpoint, whoever hosts it).
    pub name: String,
    /// `server.address`: the host the calls go to.
    pub address: String,
    /// `server.port`.
    pub port: u16,
    /// The transport the configuration chose (the one tried first).
    pub transport: UpstreamTransport,
}

/// The provider port.
#[async_trait]
pub trait ModelProvider: Send + Sync {
    /// The name the configuration gives it.
    fn id(&self) -> &str;
    /// Whether it answers `wire` as it is (no translation).
    fn speaks(&self, wire: Wire) -> bool;
    /// What the GenAI conventions need to name it: `gen_ai.provider.name`, `server.address`, `server.port`.
    fn target(&self) -> &ProviderTarget;
    /// The wire it speaks upstream. Only a [`UpstreamWire::Responses`] provider can read an item the gateway does not
    /// translate (a `compaction` item that is not the gateway's).
    fn upstream_wire(&self) -> UpstreamWire {
        UpstreamWire::Responses
    }
    /// Whether it implements this optional Responses endpoint, as `providers[].supports` declares. Only a Responses
    /// upstream can; every other adapter answers `false`.
    fn supports(&self, _endpoint: ResponsesEndpoint) -> bool {
        false
    }
    /// Send one call and return as soon as the answer's headers arrive.
    ///
    /// # Errors
    /// A [`ProviderError`] when no answer came. A provider's own error status is an `Ok` response.
    async fn send(
        &self,
        wire: Wire,
        request: UpstreamRequest,
    ) -> Result<UpstreamResponse, ProviderError>;

    /// Count the input tokens of a Responses request (`POST {openai}/responses/input_tokens`, ADR-AG-0001) without
    /// running the model. `request.body` is the caller's body, its `model` already the provider's name.
    ///
    /// `Ok(None)` (the default) means this provider has no way to count: the gateway counts with the
    /// model's tokenizer instead. A provider's own error status is an `Ok(Some(..))` in OpenAI's error shape.
    ///
    /// # Errors
    /// A [`ProviderError`] when no answer came, or the request has what the provider's wire cannot carry.
    async fn count_input_tokens(
        &self,
        _request: UpstreamRequest,
    ) -> Result<Option<CountAnswer>, ProviderError> {
        Ok(None)
    }

    /// Whether the provider is a Responses upstream that keeps the responses it answers (`previous_response_id` can go to
    /// it as it is). A translated wire (Chat Completions, Anthropic, Gemini) does not. Default: no.
    fn keeps_responses(&self) -> bool {
        false
    }

    /// Ask the provider to delete the response `id` it holds (`DELETE {baseUrl}/responses/{id}`). Best effort: the gateway
    /// logs and meters a failure and never fails its caller for it (ADR-AG-0001). Default: nothing to delete, a translated
    /// wire holds no response.
    ///
    /// # Errors
    /// A [`ProviderError`] when the provider could not be asked or refused.
    async fn delete_response(&self, _id: &str) -> Result<(), ProviderError> {
        Ok(())
    }
}

/// OpenAI's count object, `{"object":"response.input_tokens","input_tokens":N}` (the `openai` SDK's
/// `InputTokenCountResponse`).
#[must_use]
pub fn count_object(input_tokens: u64) -> Bytes {
    Bytes::from(
        serde_json::json!({"object": "response.input_tokens", "input_tokens": input_tokens})
            .to_string(),
    )
}

/// `DELETE {base_url}/responses/{id}` with the provider's key. A `404` is a success: the response is gone either way.
pub(crate) async fn delete_upstream(
    client: &reqwest::Client,
    base_url: &str,
    key: Option<&str>,
    id: &str,
) -> Result<(), ProviderError> {
    let mut call = client.delete(format!("{base_url}/responses/{id}"));
    if let Some(key) = key {
        let mut value = HeaderValue::from_str(&format!("Bearer {key}"))
            .map_err(|_| ProviderError::Unreachable)?;
        value.set_sensitive(true);
        call = call.header(axum::http::header::AUTHORIZATION, value);
    }
    let response = call.send().await.map_err(classify)?;
    if response.status().is_success() || response.status() == reqwest::StatusCode::NOT_FOUND {
        Ok(())
    } else {
        Err(ProviderError::Interrupted)
    }
}

/// A provider that speaks OpenAI's wires at `base_url` (`https://api.deepinfra.com/v1/openai`) and
/// takes a bearer key, read from a mounted file at start.
pub struct OpenAiCompatible {
    id: String,
    base_url: String,
    wires: Vec<Wire>,
    key: Option<zeroize::Zeroizing<String>>,
    target: ProviderTarget,
    client: reqwest::Client,
    supports: Vec<ResponsesEndpoint>,
    /// Whether the upstream keeps the responses it answers (`providers[].keepsResponses`, default `true`).
    keeps: bool,
}

impl OpenAiCompatible {
    /// A provider. `read_timeout` bounds the wait for each piece of the answer (not the whole
    /// answer: a generation may run for minutes while it streams).
    ///
    /// # Errors
    /// When the HTTP client cannot be built.
    pub fn new(
        id: String,
        base_url: &str,
        wires: Vec<Wire>,
        key: Option<String>,
        genai_name: String,
        read_timeout: Duration,
    ) -> Result<Self, reqwest::Error> {
        Self::build(id, base_url, wires, key, genai_name, read_timeout, false)
    }

    /// As [`Self::new`], for a provider that is reached directly, whatever proxy the environment names: the call of a person's own key,
    /// which carries the person's key to the provider's fixed host and to nowhere else.
    ///
    /// # Errors
    /// When the HTTP client cannot be built.
    pub fn new_direct(
        id: String,
        base_url: &str,
        wires: Vec<Wire>,
        key: Option<String>,
        genai_name: String,
        read_timeout: Duration,
    ) -> Result<Self, reqwest::Error> {
        Self::build(id, base_url, wires, key, genai_name, read_timeout, true)
    }

    fn build(
        id: String,
        base_url: &str,
        wires: Vec<Wire>,
        key: Option<String>,
        genai_name: String,
        read_timeout: Duration,
        direct: bool,
    ) -> Result<Self, reqwest::Error> {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(read_timeout)
            // A provider that redirects is misconfigured; following would send the key elsewhere.
            .redirect(reqwest::redirect::Policy::none());
        if direct {
            builder = builder.no_proxy();
        }
        let client = builder.build()?;
        let url = reqwest::Url::parse(base_url).ok();
        let address = url
            .as_ref()
            .and_then(|u| u.host_str())
            .unwrap_or_default()
            .to_owned();
        let port = url
            .as_ref()
            .and_then(reqwest::Url::port_or_known_default)
            .unwrap_or(0);
        let target = ProviderTarget {
            name: genai_name,
            address,
            port,
            transport: UpstreamTransport::Sse,
        };
        Ok(Self {
            id,
            base_url: base_url.trim_end_matches('/').to_owned(),
            wires,
            key: key.map(zeroize::Zeroizing::new),
            target,
            client,
            supports: Vec::new(),
            keeps: true,
        })
    }

    /// Declare the optional Responses endpoints this upstream implements (`providers[].supports`).
    #[must_use]
    pub fn with_supports(mut self, supports: Vec<ResponsesEndpoint>) -> Self {
        self.supports = supports;
        self
    }

    /// Say whether this Responses upstream keeps the responses it answers (`providers[].keepsResponses`). `false` for a
    /// server that speaks the wire but keeps nothing (llama.cpp): the gateway then serves `previous_response_id` from its
    /// own store, as for a translated wire, and never asks the upstream to delete a response (ADR-AG-0001).
    #[must_use]
    pub fn with_keeps_responses(mut self, keeps: bool) -> Self {
        self.keeps = keeps;
        self
    }
}

#[async_trait]
impl ModelProvider for OpenAiCompatible {
    fn id(&self) -> &str {
        &self.id
    }

    fn speaks(&self, wire: Wire) -> bool {
        self.wires.contains(&wire)
    }

    fn target(&self) -> &ProviderTarget {
        &self.target
    }

    fn supports(&self, endpoint: ResponsesEndpoint) -> bool {
        self.supports.contains(&endpoint)
    }

    fn keeps_responses(&self) -> bool {
        self.keeps && self.wires.contains(&Wire::Responses)
    }

    async fn delete_response(&self, id: &str) -> Result<(), ProviderError> {
        delete_upstream(
            &self.client,
            &self.base_url,
            self.key.as_ref().map(|k| k.as_str()),
            id,
        )
        .await
    }

    async fn send(
        &self,
        wire: Wire,
        request: UpstreamRequest,
    ) -> Result<UpstreamResponse, ProviderError> {
        let suffix = request.endpoint.map_or("", ResponsesEndpoint::suffix);
        let mut call = self
            .client
            .post(format!("{}{}{suffix}", self.base_url, wire.upstream_path()))
            .header(axum::http::header::CONTENT_TYPE, "application/json");
        for (name, value) in request.headers {
            call = call.header(name, value);
        }
        if let Some(key) = &self.key {
            let mut value = HeaderValue::from_str(&format!("Bearer {}", key.as_str()))
                .map_err(|_| ProviderError::Unreachable)?;
            value.set_sensitive(true);
            call = call.header(axum::http::header::AUTHORIZATION, value);
        }
        let response = call.body(request.body).send().await.map_err(classify)?;
        let status = response.status().as_u16();
        let retry_after = retry_after_seconds(response.headers());
        let content_type = response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let streaming = response.status().is_success()
            && content_type
                .as_deref()
                .is_some_and(|ct| ct.starts_with("text/event-stream"));
        let body = if streaming {
            UpstreamBody::Stream(
                sse_chunks(response.bytes_stream().map(|chunk| chunk.map_err(classify))).boxed(),
            )
        } else {
            UpstreamBody::Full(response.bytes().await.map_err(classify)?)
        };
        Ok(UpstreamResponse {
            status,
            content_type,
            transport: UpstreamTransport::Sse,
            retry_after,
            unreadable_usage: false,
            body,
        })
    }

    /// Passes the call through to `POST {baseUrl}/responses/input_tokens` when the provider declares
    /// `input_tokens`; `None` otherwise.
    async fn count_input_tokens(
        &self,
        request: UpstreamRequest,
    ) -> Result<Option<CountAnswer>, ProviderError> {
        if !self.supports.contains(&ResponsesEndpoint::InputTokens) {
            return Ok(None);
        }
        let mut call = self
            .client
            .post(format!("{}/responses/input_tokens", self.base_url))
            .header(axum::http::header::CONTENT_TYPE, "application/json");
        for (name, value) in request.headers {
            call = call.header(name, value);
        }
        if let Some(key) = &self.key {
            let mut value = HeaderValue::from_str(&format!("Bearer {}", key.as_str()))
                .map_err(|_| ProviderError::Unreachable)?;
            value.set_sensitive(true);
            call = call.header(axum::http::header::AUTHORIZATION, value);
        }
        let response = call.body(request.body).send().await.map_err(classify)?;
        let status = response.status().as_u16();
        let body = response.bytes().await.map_err(classify)?;
        Ok(Some(CountAnswer { status, body }))
    }
}

/// Raw SSE bytes as [`Chunk`]s: each network chunk goes on untouched in `raw`, with the Responses events
/// it completes. Events that complete only at the end of the stream follow in a last chunk with no bytes.
pub fn sse_chunks<S>(bytes: S) -> impl Stream<Item = Result<Chunk, ProviderError>> + Send
where
    S: Stream<Item = Result<Bytes, ProviderError>> + Send + Unpin + 'static,
{
    let mut bytes = bytes;
    async_stream::stream! {
        let mut reader = SseReader::new();
        while let Some(item) = bytes.next().await {
            match item {
                Ok(raw) => {
                    let events = reader.feed(&raw).iter().map(|d| decode_responses(d)).collect();
                    yield Ok(Chunk { raw, events });
                }
                Err(error) => {
                    yield Err(error);
                    return;
                }
            }
        }
        let events: Vec<_> = reader.finish().iter().map(|d| decode_responses(d)).collect();
        if !events.is_empty() {
            yield Ok(Chunk { raw: Bytes::new(), events });
        }
    }
}

pub(crate) fn classify(error: reqwest::Error) -> ProviderError {
    if error.is_timeout() {
        ProviderError::Timeout
    } else if error.is_connect() {
        ProviderError::Unreachable
    } else {
        ProviderError::Interrupted
    }
}

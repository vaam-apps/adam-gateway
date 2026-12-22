//! The Chat Completions upstreams (ADR-0058, amended 2026-12-02; ADR-AG-0005): every provider that speaks
//! `POST {baseUrl}/chat/completions`. One HTTP transport, [`ChatUpstream`], carries each provider's own adapter
//! ([`ChatAdapter`]): DeepInfra, OpenRouter, Fireworks AI, Together AI and Mistral AI each have one, and
//! [`ChatCompletions`] is the `chat_completions` wire for a self-hosted server (llama.cpp, vLLM), with the differences in
//! its `chat` block. It serves the Responses front door by translating at the edge (`chat.rs`): the request in, the
//! events out. The call always goes upstream streamed; a caller that did not ask for a stream gets the collected
//! Responses object.
//!
//! No provider read on 2026-12-02 documents a WebSocket mode for Chat Completions (OpenAI's is for the
//! Responses API; Fireworks, Together and Mistral have WebSockets for audio only), so these adapters are SSE only.

use std::time::Duration;

use async_trait::async_trait;
use axum::http::HeaderValue;
use bytes::Bytes;
use futures_util::stream::BoxStream;
use futures_util::{Stream, StreamExt as _};
use serde_json::{Map, Value};

use crate::chat::{ChatAdapter, ChatDecoder, ChatFlavour, ResponsesRenderer, SelfHosted};
use crate::event::{Chunk, WireDecoder};
use crate::provider::{
    ModelProvider, ProviderError, ProviderTarget, UpstreamBody, UpstreamRequest, UpstreamResponse,
    UpstreamTransport, UpstreamWire, classify,
};
use crate::sse::SseReader;
use crate::wire::Wire;

/// A provider that speaks Chat Completions at `base_url` and takes a bearer key, read through adapter `A`.
pub struct ChatUpstream<A> {
    id: String,
    base_url: String,
    wires: Vec<Wire>,
    key: Option<zeroize::Zeroizing<String>>,
    adapter: A,
    target: ProviderTarget,
    client: reqwest::Client,
}

/// The `chat_completions` wire: a self-hosted OpenAI-compatible server, its differences in the `chat` block.
pub type ChatCompletions = ChatUpstream<SelfHosted>;

impl ChatCompletions {
    /// A self-hosted provider. `read_timeout` bounds the wait for each piece of the answer.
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
        flavour: ChatFlavour,
    ) -> Result<Self, reqwest::Error> {
        Self::with_adapter(
            id,
            base_url,
            wires,
            key,
            genai_name,
            read_timeout,
            SelfHosted { flavour },
        )
    }
}

impl<A: ChatAdapter> ChatUpstream<A> {
    /// A provider read through `adapter`. `read_timeout` bounds the wait for each piece of the answer.
    ///
    /// # Errors
    /// When the HTTP client cannot be built.
    pub fn with_adapter(
        id: String,
        base_url: &str,
        wires: Vec<Wire>,
        key: Option<String>,
        genai_name: String,
        read_timeout: Duration,
        adapter: A,
    ) -> Result<Self, reqwest::Error> {
        Self::build(
            id,
            base_url,
            wires,
            key,
            genai_name,
            read_timeout,
            adapter,
            false,
        )
    }

    /// As [`Self::with_adapter`], for a provider that is reached directly, whatever proxy the environment names (the call of a
    /// person's own key).
    ///
    /// # Errors
    /// When the HTTP client cannot be built.
    pub fn with_adapter_direct(
        id: String,
        base_url: &str,
        wires: Vec<Wire>,
        key: Option<String>,
        genai_name: String,
        read_timeout: Duration,
        adapter: A,
    ) -> Result<Self, reqwest::Error> {
        Self::build(
            id,
            base_url,
            wires,
            key,
            genai_name,
            read_timeout,
            adapter,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        id: String,
        base_url: &str,
        wires: Vec<Wire>,
        key: Option<String>,
        genai_name: String,
        read_timeout: Duration,
        adapter: A,
        direct: bool,
    ) -> Result<Self, reqwest::Error> {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(read_timeout)
            .redirect(reqwest::redirect::Policy::none());
        if direct {
            builder = builder.no_proxy();
        }
        let client = builder.build()?;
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
            wires,
            key: key.map(zeroize::Zeroizing::new),
            adapter,
            target,
            client,
        })
    }
}

/// One answer's three stages: SSE bytes to data, data to events, events to the Responses rendering.
struct Translation<D> {
    reader: SseReader,
    decoder: D,
    renderer: ResponsesRenderer,
    /// Whether a count the provider gave could not be read (see [`crate::tokens::Usage::unreadable`]).
    unreadable: bool,
}

/// Whether any of `events` carries a count that could not be read.
fn has_unreadable(events: &[crate::event::Event]) -> bool {
    events.iter().any(|event| match event {
        crate::event::Event::Done { meta, .. } | crate::event::Event::Failed { meta } => {
            meta.usage.as_ref().is_some_and(|u| u.unreadable)
        }
        crate::event::Event::Progress { usage } => usage.unreadable,
        _ => false,
    })
}

impl<D: WireDecoder> Translation<D> {
    fn new(decoder: D, model: &str, request: &Map<String, Value>) -> Self {
        Self {
            reader: SseReader::new(),
            decoder,
            renderer: ResponsesRenderer::new(model).echoing(request),
            unreadable: false,
        }
    }

    fn feed(&mut self, bytes: &[u8]) -> Option<Chunk> {
        let mut events = Vec::new();
        for data in self.reader.feed(bytes) {
            events.extend(self.decoder.feed(&data));
        }
        self.unreadable |= has_unreadable(&events);
        (!events.is_empty()).then(|| self.renderer.chunk(events))
    }

    fn end(&mut self) -> Option<Chunk> {
        let mut events = Vec::new();
        for data in self.reader.finish() {
            events.extend(self.decoder.feed(&data));
        }
        events.extend(self.decoder.finish());
        self.unreadable |= has_unreadable(&events);
        (!events.is_empty()).then(|| self.renderer.chunk(events))
    }
}

/// A provider's SSE bytes as gateway chunks, through that wire's decoder. A stream that ends before its answer
/// did was cut. `request` is the create, whose settings the answer repeats.
pub fn translated_chunks<D, S>(
    bytes: S,
    model: String,
    request: Map<String, Value>,
    decoder: D,
) -> impl Stream<Item = Result<Chunk, ProviderError>> + Send
where
    D: WireDecoder + 'static,
    S: Stream<Item = Result<Bytes, ProviderError>> + Send + Unpin + 'static,
{
    let mut bytes = bytes;
    async_stream::stream! {
        let mut translation = Translation::new(decoder, &model, &request);
        while let Some(item) = bytes.next().await {
            match item {
                Ok(raw) => {
                    if let Some(chunk) = translation.feed(&raw) {
                        yield Ok(chunk);
                    }
                }
                Err(error) => {
                    yield Err(error);
                    return;
                }
            }
        }
        if let Some(chunk) = translation.end() {
            yield Ok(chunk);
        }
        if !translation.decoder.is_done() {
            yield Err(ProviderError::Interrupted);
        }
    }
}

/// The whole Responses object of a streamed answer.
///
/// # Errors
/// [`ProviderError::Interrupted`] when the stream ended before the answer did.
pub async fn collect_response<D, S>(
    bytes: S,
    model: &str,
    request: &Map<String, Value>,
    decoder: D,
) -> Result<Value, ProviderError>
where
    D: WireDecoder,
    S: Stream<Item = Result<Bytes, ProviderError>> + Send + Unpin + 'static,
{
    collect_response_flagged(bytes, model, request, decoder)
        .await
        .map(|(response, _)| response)
}

/// [`collect_response`], and whether a count the provider gave could not be read. The flag stays inside the gateway: a call on a
/// person's own key reads it as no count.
///
/// # Errors
/// [`ProviderError::Interrupted`] when the stream ended before the answer did.
pub async fn collect_response_flagged<D, S>(
    bytes: S,
    model: &str,
    request: &Map<String, Value>,
    decoder: D,
) -> Result<(Value, bool), ProviderError>
where
    D: WireDecoder,
    S: Stream<Item = Result<Bytes, ProviderError>> + Send + Unpin + 'static,
{
    let mut bytes = bytes;
    let mut translation = Translation::new(decoder, model, request);
    while let Some(item) = bytes.next().await {
        translation.feed(&item?);
    }
    translation.end();
    let unreadable = translation.unreadable;
    translation
        .renderer
        .response()
        .cloned()
        .map(|response| (response, unreadable))
        .ok_or(ProviderError::Interrupted)
}

#[async_trait]
impl<A: ChatAdapter> ModelProvider for ChatUpstream<A> {
    fn id(&self) -> &str {
        &self.id
    }

    fn speaks(&self, wire: Wire) -> bool {
        self.wires.contains(&wire)
    }

    fn target(&self) -> &ProviderTarget {
        &self.target
    }

    fn upstream_wire(&self) -> UpstreamWire {
        self.adapter.wire()
    }

    async fn send(
        &self,
        _wire: Wire,
        request: UpstreamRequest,
    ) -> Result<UpstreamResponse, ProviderError> {
        let Ok(Value::Object(body)) = serde_json::from_slice(&request.body) else {
            return Err(ProviderError::Unsupported("the body is not a JSON object"));
        };
        let streaming = body.get("stream").and_then(Value::as_bool) == Some(true);
        let model = body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let chat = self
            .adapter
            .request(&body)
            .map_err(ProviderError::Unsupported)?;
        let mut call = self
            .client
            .post(format!("{}/chat/completions", self.base_url))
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
        let response = call.body(chat.to_string()).send().await.map_err(classify)?;
        let status = response.status().as_u16();
        // A provider's own error keeps its status. Its body becomes OpenAI's shape when the adapter knows the provider's
        // own; the `chat_completions` wire passes it on as it is.
        if !response.status().is_success() {
            let content_type = response
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let retry_after = crate::provider::retry_after_seconds(response.headers());
            let bytes = response.bytes().await.map_err(classify)?;
            let (content_type, bytes) = match self.adapter.error_body(status, &bytes) {
                Some(error) => (
                    Some("application/json".to_owned()),
                    Bytes::from(error.to_string()),
                ),
                None => (content_type, bytes),
            };
            return Ok(UpstreamResponse {
                status,
                content_type,
                transport: UpstreamTransport::Sse,
                retry_after,
                unreadable_usage: false,
                body: UpstreamBody::Full(bytes),
            });
        }
        let bytes: BoxStream<'static, Result<Bytes, ProviderError>> = response
            .bytes_stream()
            .map(|chunk| chunk.map_err(classify))
            .boxed();
        let decoder = ChatDecoder::with(self.adapter.clone());
        if streaming {
            Ok(UpstreamResponse {
                status,
                content_type: Some("text/event-stream".to_owned()),
                transport: UpstreamTransport::Sse,
                retry_after: None,
                unreadable_usage: false,
                body: UpstreamBody::Stream(translated_chunks(bytes, model, body, decoder).boxed()),
            })
        } else {
            let (whole, unreadable_usage) =
                collect_response_flagged(bytes, &model, &body, decoder).await?;
            Ok(UpstreamResponse {
                unreadable_usage,
                status,
                content_type: Some("application/json".to_owned()),
                transport: UpstreamTransport::Sse,
                retry_after: None,
                body: UpstreamBody::Full(Bytes::from(whole.to_string())),
            })
        }
    }
}

//! The Anthropic Messages adapter (ADR-0058, amended 2026-12-02): `POST {baseUrl}/messages` over SSE, behind the
//! Responses front door. The request is translated at the gateway's edge (`anthropic.rs`), the event stream
//! becomes the gateway's events, and the answer is rendered as Responses, so the compact stream and the usage
//! facts are the same as for any provider.
//!
//! Anthropic offers no WebSocket transport for Messages in the docs read on 2026-12-02 (the streaming page is
//! SSE only; a docs-domain search found none), so this adapter is SSE only.

use std::time::Duration;

use async_trait::async_trait;
use axum::http::HeaderValue;
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use serde_json::Value;

use crate::anthropic::{
    AnthropicSettings, Auth, MessagesDecoder, error_to_openai, to_messages_request,
};
use crate::provider::count_object;
use crate::provider::{
    CountAnswer, ModelProvider, ProviderError, ProviderTarget, UpstreamBody, UpstreamRequest,
    UpstreamResponse, UpstreamTransport, UpstreamWire, classify,
};
use crate::provider_chat::translated_chunks;
use crate::wire::Wire;

/// A provider that speaks Anthropic's Messages API at `base_url` (`https://api.anthropic.com/v1`).
pub struct AnthropicMessages {
    id: String,
    base_url: String,
    wires: Vec<Wire>,
    key: Option<zeroize::Zeroizing<String>>,
    settings: AnthropicSettings,
    target: ProviderTarget,
    client: reqwest::Client,
}

impl AnthropicMessages {
    /// A provider. `read_timeout` bounds the wait for each piece of the answer.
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
        settings: AnthropicSettings,
    ) -> Result<Self, reqwest::Error> {
        Self::build(
            id,
            base_url,
            wires,
            key,
            genai_name,
            read_timeout,
            settings,
            false,
        )
    }

    /// As [`Self::new`], for a provider that is reached directly, whatever proxy the environment names (the call of a person's own key).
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
        settings: AnthropicSettings,
    ) -> Result<Self, reqwest::Error> {
        Self::build(
            id,
            base_url,
            wires,
            key,
            genai_name,
            read_timeout,
            settings,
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
        settings: AnthropicSettings,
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
            settings,
            target,
            client,
        })
    }
}

#[async_trait]
impl ModelProvider for AnthropicMessages {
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
        UpstreamWire::AnthropicMessages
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
        let messages =
            to_messages_request(&body, &self.settings).map_err(ProviderError::Unsupported)?;
        let mut call = self
            .client
            .post(format!("{}/messages", self.base_url))
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .header("anthropic-version", self.settings.version.as_str());
        for (name, value) in request.headers {
            call = call.header(name, value);
        }
        if let Some(key) = &self.key {
            let (name, text) = match self.settings.auth {
                Auth::XApiKey => ("x-api-key", key.to_string()),
                Auth::Bearer => ("authorization", format!("Bearer {}", key.as_str())),
            };
            let mut value = HeaderValue::from_str(&text).map_err(|_| ProviderError::Unreachable)?;
            value.set_sensitive(true);
            call = call.header(name, value);
        }
        let response = call
            .body(messages.to_string())
            .send()
            .await
            .map_err(classify)?;
        answer(response, streaming, model, body).await
    }

    /// Translates the request as a call is, keeps what `POST {baseUrl}/messages/count_tokens` takes (`model`,
    /// `messages`, `system`, `tools`, `tool_choice`, `thinking`) and maps `{"input_tokens": N}` to OpenAI's count.
    async fn count_input_tokens(
        &self,
        request: UpstreamRequest,
    ) -> Result<Option<CountAnswer>, ProviderError> {
        let Ok(Value::Object(body)) = serde_json::from_slice(&request.body) else {
            return Err(ProviderError::Unsupported("the body is not a JSON object"));
        };
        let translated =
            to_messages_request(&body, &self.settings).map_err(ProviderError::Unsupported)?;
        let counted: serde_json::Map<String, Value> = translated
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(key, _)| {
                [
                    "model",
                    "messages",
                    "system",
                    "tools",
                    "tool_choice",
                    "thinking",
                ]
                .contains(&key.as_str())
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let mut call = self
            .client
            .post(format!("{}/messages/count_tokens", self.base_url))
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .header("anthropic-version", self.settings.version.as_str());
        for (name, value) in request.headers {
            call = call.header(name, value);
        }
        if let Some(key) = &self.key {
            let (name, text) = match self.settings.auth {
                Auth::XApiKey => ("x-api-key", key.to_string()),
                Auth::Bearer => ("authorization", format!("Bearer {}", key.as_str())),
            };
            let mut value = HeaderValue::from_str(&text).map_err(|_| ProviderError::Unreachable)?;
            value.set_sensitive(true);
            call = call.header(name, value);
        }
        let response = call
            .body(Value::Object(counted).to_string())
            .send()
            .await
            .map_err(classify)?;
        let status = response.status().as_u16();
        let bytes = response.bytes().await.map_err(classify)?;
        let body = if (200..300).contains(&status) {
            let tokens = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|v| v.get("input_tokens").and_then(Value::as_u64))
                .ok_or(ProviderError::Interrupted)?;
            count_object(tokens)
        } else {
            error_to_openai(&bytes).map_or(bytes, |v| Bytes::from(v.to_string()))
        };
        Ok(Some(CountAnswer { status, body }))
    }
}

/// The answer to a Messages call, as the gateway hands it on: an error body reshaped as OpenAI's, a stream translated to
/// the gateway's chunks, or (for a caller that did not stream) the whole Responses object. Shared with the Vertex AI
/// transport ([`crate::provider_vertex`]), which carries the same Messages body and events.
pub(crate) async fn answer(
    response: reqwest::Response,
    streaming: bool,
    model: String,
    body: serde_json::Map<String, Value>,
) -> Result<UpstreamResponse, ProviderError> {
    let status = response.status().as_u16();
    if !response.status().is_success() {
        // Anthropic's error body is its own shape; the front door speaks OpenAI's.
        let retry_after = crate::provider::retry_after_seconds(response.headers());
        let bytes = response.bytes().await.map_err(classify)?;
        let body = error_to_openai(&bytes).map_or(bytes, |v| Bytes::from(v.to_string()));
        return Ok(UpstreamResponse {
            status,
            content_type: Some("application/json".to_owned()),
            transport: UpstreamTransport::Sse,
            retry_after,
            unreadable_usage: false,
            body: UpstreamBody::Full(body),
        });
    }
    let bytes: BoxStream<'static, Result<Bytes, ProviderError>> = response
        .bytes_stream()
        .map(|chunk| chunk.map_err(classify))
        .boxed();
    if streaming {
        Ok(UpstreamResponse {
            status,
            content_type: Some("text/event-stream".to_owned()),
            transport: UpstreamTransport::Sse,
            retry_after: None,
            unreadable_usage: false,
            body: UpstreamBody::Stream(
                translated_chunks(bytes, model, body, MessagesDecoder::new()).boxed(),
            ),
        })
    } else {
        let (whole, unreadable_usage) = crate::provider_chat::collect_response_flagged(
            bytes,
            &model,
            &body,
            MessagesDecoder::new(),
        )
        .await?;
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

//! The Gemini adapter (ADR-0058, amended 2026-12-02): `POST {baseUrl}/models/{model}:streamGenerateContent?alt=sse`
//! over SSE, behind the Responses front door. The request is translated at the gateway's edge (`gemini.rs`), the event stream
//! becomes the gateway's events, and the answer is rendered as Responses, so the compact stream and the usage
//! facts are the same as for any provider.
//!
//! Gemini's Live API is a WebSocket (`BidiGenerateContent`) for real-time voice and vision, in preview, and is
//! not presented as a text-generation transport (docs read 2026-12-02), so this adapter is SSE only.

use std::time::Duration;

use async_trait::async_trait;
use axum::http::HeaderValue;
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use serde_json::Value;

use crate::gemini::{GeminiDecoder, GeminiSettings, error_to_openai, to_gemini_request};
use crate::provider::count_object;
use crate::provider::{
    CountAnswer, ModelProvider, ProviderError, ProviderTarget, UpstreamBody, UpstreamRequest,
    UpstreamResponse, UpstreamTransport, UpstreamWire, classify,
};
use crate::provider_chat::{collect_response, translated_chunks};
use crate::wire::Wire;

/// A provider that speaks Gemini's native API at `base_url` (`https://generativelanguage.googleapis.com/v1beta`).
pub struct GeminiGenerateContent {
    id: String,
    base_url: String,
    wires: Vec<Wire>,
    key: Option<String>,
    settings: GeminiSettings,
    target: ProviderTarget,
    client: reqwest::Client,
}

impl GeminiGenerateContent {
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
        settings: GeminiSettings,
    ) -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(read_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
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
            key,
            settings,
            target,
            client,
        })
    }
}

#[async_trait]
impl ModelProvider for GeminiGenerateContent {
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
        UpstreamWire::GeminiGenerateContent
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
        // The model is in the path. It comes from the catalogue, never the caller, and must still be one segment.
        if model.is_empty() || model.contains(['/', '?', '#', ':']) {
            return Err(ProviderError::Unsupported(
                "the provider model name is not a path segment",
            ));
        }
        let messages =
            to_gemini_request(&body, self.settings).map_err(ProviderError::Unsupported)?;
        let mut call = self
            .client
            .post(format!(
                "{}/models/{model}:streamGenerateContent?alt=sse",
                self.base_url
            ))
            .header(axum::http::header::CONTENT_TYPE, "application/json");
        for (name, value) in request.headers {
            call = call.header(name, value);
        }
        if let Some(key) = &self.key {
            let mut value = HeaderValue::from_str(key).map_err(|_| ProviderError::Unreachable)?;
            value.set_sensitive(true);
            call = call.header("x-goog-api-key", value);
        }
        let response = call
            .body(messages.to_string())
            .send()
            .await
            .map_err(classify)?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            // Gemini's error body is its own shape; the front door speaks OpenAI's.
            let bytes = response.bytes().await.map_err(classify)?;
            let body = error_to_openai(&bytes).map_or(bytes, |v| Bytes::from(v.to_string()));
            return Ok(UpstreamResponse {
                status,
                content_type: Some("application/json".to_owned()),
                transport: UpstreamTransport::Sse,
                retry_after: None,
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
                    translated_chunks(bytes, model, body, GeminiDecoder::new()).boxed(),
                ),
            })
        } else {
            let whole = collect_response(bytes, &model, &body, GeminiDecoder::new()).await?;
            Ok(UpstreamResponse {
                status,
                content_type: Some("application/json".to_owned()),
                transport: UpstreamTransport::Sse,
                retry_after: None,
                unreadable_usage: false,
                body: UpstreamBody::Full(Bytes::from(whole.to_string())),
            })
        }
    }

    /// Translates the request as a call is and asks `POST {baseUrl}/models/{model}:countTokens` with it as a
    /// `generateContentRequest` (the form that counts the system instruction and the tools too); maps `totalTokens`
    /// to OpenAI's count.
    async fn count_input_tokens(
        &self,
        request: UpstreamRequest,
    ) -> Result<Option<CountAnswer>, ProviderError> {
        let Ok(Value::Object(body)) = serde_json::from_slice(&request.body) else {
            return Err(ProviderError::Unsupported("the body is not a JSON object"));
        };
        let model = body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if model.is_empty() || model.contains(['/', '?', '#', ':']) {
            return Err(ProviderError::Unsupported(
                "the provider model name is not a path segment",
            ));
        }
        let mut translated =
            to_gemini_request(&body, self.settings).map_err(ProviderError::Unsupported)?;
        // The count takes no output limit or sampling, and the request names its model.
        if let Some(object) = translated.as_object_mut() {
            object.remove("generationConfig");
            object.insert("model".to_owned(), Value::String(format!("models/{model}")));
        }
        let mut call = self
            .client
            .post(format!("{}/models/{model}:countTokens", self.base_url))
            .header(axum::http::header::CONTENT_TYPE, "application/json");
        for (name, value) in request.headers {
            call = call.header(name, value);
        }
        if let Some(key) = &self.key {
            let mut value = HeaderValue::from_str(key).map_err(|_| ProviderError::Unreachable)?;
            value.set_sensitive(true);
            call = call.header("x-goog-api-key", value);
        }
        let response = call
            .body(serde_json::json!({"generateContentRequest": translated}).to_string())
            .send()
            .await
            .map_err(classify)?;
        let status = response.status().as_u16();
        let bytes = response.bytes().await.map_err(classify)?;
        let body = if (200..300).contains(&status) {
            let tokens = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|v| v.get("totalTokens").and_then(Value::as_u64))
                .ok_or(ProviderError::Interrupted)?;
            count_object(tokens)
        } else {
            error_to_openai(&bytes).map_or(bytes, |v| Bytes::from(v.to_string()))
        };
        Ok(Some(CountAnswer { status, body }))
    }
}

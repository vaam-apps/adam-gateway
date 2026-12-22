//! Anthropic's models on Amazon Bedrock (`upstreamWire: anthropic_bedrock`), behind the Responses front door. The
//! request is the Messages request `anthropic.rs` builds, reshaped for Bedrock; the answer is AWS's event-stream framing
//! (`eventstream.rs`) around the same Messages events, which go through the same decoder as the Anthropic adapter's.
//!
//! What differs from Anthropic's own API, each read on 2026-12-05 (*verified 2026-12-05* unless marked):
//!
//! - The call is `POST {baseUrl}/model/{modelId}/invoke-with-response-stream` (AWS's `InvokeModelWithResponseStream`
//!   reference). The model id, an inference profile id or an ARN, is in the path, percent-encoded except for the
//!   unreserved characters and `:`, as Anthropic's Bedrock SDK writes it (`urllib.parse.quote(model, safe=":;")`).
//! - The body has `anthropic_version` (`bedrock-2023-05-31`, the value AWS's Claude request page requires) and no
//!   `model` and no `stream`: Anthropic's Bedrock SDK removes both, and the endpoint decides streaming.
//! - The answer is `application/vnd.amazon.eventstream`. Each `chunk` event's payload is `{"bytes": "<base64>"}`, the
//!   base64 of one Messages event's JSON (Anthropic's Bedrock SDK decodes it so). An exception arrives as a message with
//!   `:message-type: exception` and its name in `:exception-type` (AWS lists `internalServerException`,
//!   `modelStreamErrorException`, `modelTimeoutException`, `serviceUnavailableException`, `throttlingException`,
//!   `validationException`); it becomes a Messages `error` event, as the SDK makes it.
//! - The key is an Amazon Bedrock API key, sent as `Authorization: Bearer KEY` (AWS's "Use an Amazon Bedrock API key").
//!   SigV4 signing with an access key pair is not in this adapter.
//! - Bedrock takes images as base64 only: Anthropic's page lists URL sources for images and documents as not
//!   supported, so a URL image is refused here instead of failing upstream.
//! - An error before the stream is AWS's JSON error: the type in `X-Amzn-Errortype` (or `__type`/`code` in the body,
//!   Smithy's restJson1 rules), the text in `message`. It is reshaped to OpenAI's error, as the Anthropic adapter does.
//!
//! Bedrock has no WebSocket transport for this API, so the adapter is HTTP only. Token counting through Bedrock's
//! `CountTokens` is not here: the gateway counts with the catalogue's tokenizer, as for Chat Completions.

use std::time::Duration;

use async_trait::async_trait;
use axum::http::HeaderValue;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use futures_util::stream::BoxStream;
use futures_util::{Stream, StreamExt as _};
use serde_json::{Map, Value, json};

use crate::anthropic::{AnthropicSettings, Auth, MessagesDecoder, Thinking, to_messages_request};
use crate::chat::Unsupported;
use crate::eventstream::{Decoder, Message};
use crate::provider::{
    ModelProvider, ProviderError, ProviderTarget, UpstreamBody, UpstreamRequest, UpstreamResponse,
    UpstreamTransport, UpstreamWire, classify,
};
use crate::provider_chat::{collect_response, translated_chunks};
use crate::wire::Wire;

/// The `anthropic_version` AWS's Claude request page requires (*verified 2026-12-05*). Anthropic's page of the same day
/// says its newest SDKs send `2026-10-21` through Bedrock and that models numbered 4.6 or lower refuse it, so the
/// default stays the Bedrock value; `bedrock.anthropicVersion` changes it.
pub const BEDROCK_VERSION: &str = "bedrock-2023-05-31";

/// What a Bedrock provider needs (`providers[].bedrock`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BedrockSettings {
    /// The AWS region of the endpoint (`us-east-1`). The configuration checks it against `baseUrl`.
    pub region: String,
    /// The body's `anthropic_version`.
    pub anthropic_version: String,
    /// `max_tokens` when a call names none (the Messages body requires it).
    pub default_max_tokens: u64,
    /// Whether to ask for thinking.
    pub thinking: Thinking,
}

impl Default for BedrockSettings {
    fn default() -> Self {
        Self {
            region: "us-east-1".to_owned(),
            anthropic_version: BEDROCK_VERSION.to_owned(),
            default_max_tokens: AnthropicSettings::default().default_max_tokens,
            thinking: Thinking::default(),
        }
    }
}

impl BedrockSettings {
    /// The settings the Messages translation reads. `version` and `auth` are not used on this wire.
    fn messages(&self) -> AnthropicSettings {
        AnthropicSettings {
            version: self.anthropic_version.clone(),
            auth: Auth::Bearer,
            default_max_tokens: self.default_max_tokens,
            thinking: self.thinking,
        }
    }
}

/// Whether `region` is shaped like an AWS region name: lowercase words joined by `-`, the first two letters, the last
/// a number (`us-east-1`, `us-gov-west-1`, `ap-southeast-2`).
#[must_use]
pub fn is_region(region: &str) -> bool {
    let parts: Vec<&str> = region.split('-').collect();
    region.len() <= 32
        && parts.len() >= 3
        && parts[0].len() == 2
        && parts[..parts.len() - 1]
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_lowercase()))
        && parts
            .last()
            .is_some_and(|p| (1..=2).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
}

/// The model id as one path segment: every byte but the unreserved characters and `:` percent-encoded, so an ARN's `/`
/// stays inside the segment.
#[must_use]
pub fn model_segment(model: &str) -> String {
    let mut out = String::with_capacity(model.len());
    for byte in model.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~:".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// A Responses request as a Bedrock `InvokeModel` body: the Messages request without `model` and `stream`, with
/// `anthropic_version`.
///
/// # Errors
/// [`Unsupported`] for what Messages cannot carry, and for an image by URL.
pub fn to_invoke_body(
    body: &Map<String, Value>,
    settings: &BedrockSettings,
) -> Result<Value, Unsupported> {
    let mut messages = to_messages_request(body, &settings.messages())?;
    let Some(object) = messages.as_object_mut() else {
        return Err("the body is not a JSON object");
    };
    object.remove("model");
    object.remove("stream");
    object.insert(
        "anthropic_version".into(),
        Value::String(settings.anthropic_version.clone()),
    );
    let by_url = object
        .get("messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| m.get("content").and_then(Value::as_array))
        .flatten()
        .any(|block| block.get("source").and_then(|s| s.get("type")) == Some(&json!("url")));
    if by_url {
        return Err("an image by URL (Amazon Bedrock takes base64 images only)");
    }
    Ok(messages)
}

/// The shape name in an AWS error type: before the first `:`, after the first `#` (Smithy's restJson1 rules).
fn shape_name(value: &str) -> &str {
    let value = value.split(':').next().unwrap_or(value);
    value.split_once('#').map_or(value, |(_, name)| name)
}

/// An AWS error answer as OpenAI's error shape. `error_type` is the `X-Amzn-Errortype` header, when there is one.
#[must_use]
pub fn error_to_openai(error_type: Option<&str>, body: &[u8]) -> Value {
    let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let kind = error_type
        .or_else(|| parsed.get("__type").and_then(Value::as_str))
        .or_else(|| parsed.get("code").and_then(Value::as_str))
        .map_or("api_error", shape_name);
    let message = parsed
        .get("message")
        .or_else(|| parsed.get("Message"))
        .and_then(Value::as_str)
        .unwrap_or("The provider failed the call.");
    json!({"error": {"message": message, "type": kind, "param": null, "code": kind}})
}

/// One SSE event carrying `json`. Raw CR and LF can only be whitespace between JSON tokens (inside a string they are
/// escaped), so they become spaces and the event stays one `data:` line.
fn sse_event(json: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(json.len() + 8);
    out.extend_from_slice(b"data: ");
    out.extend(
        json.iter()
            .map(|b| if matches!(b, b'\r' | b'\n') { b' ' } else { *b }),
    );
    out.extend_from_slice(b"\n\n");
    out
}

/// One framed message as the Messages event it carries, as SSE; `None` for a message the gateway does not read.
///
/// # Errors
/// [`ProviderError::Interrupted`] for a `chunk` whose payload is not `{"bytes": "<base64>"}`.
fn message_event(message: &Message) -> Result<Option<Vec<u8>>, ProviderError> {
    match message.header(":message-type") {
        Some("event") if message.header(":event-type") == Some("chunk") => {
            let payload: Value =
                serde_json::from_slice(&message.payload).map_err(|_| ProviderError::Interrupted)?;
            let encoded = payload
                .get("bytes")
                .and_then(Value::as_str)
                .ok_or(ProviderError::Interrupted)?;
            let event = STANDARD
                .decode(encoded)
                .map_err(|_| ProviderError::Interrupted)?;
            Ok(Some(sse_event(&event)))
        }
        Some("exception") => {
            let payload: Value = serde_json::from_slice(&message.payload).unwrap_or(Value::Null);
            let error = json!({"type": "error", "error": {
                "type": message.header(":exception-type").unwrap_or("exception"),
                "message": payload.get("message").or_else(|| payload.get("Message")).and_then(Value::as_str).unwrap_or(""),
            }});
            Ok(Some(sse_event(error.to_string().as_bytes())))
        }
        Some("error") => {
            let error = json!({"type": "error", "error": {
                "type": message.header(":error-code").unwrap_or("error"),
                "message": message.header(":error-message").unwrap_or(""),
            }});
            Ok(Some(sse_event(error.to_string().as_bytes())))
        }
        _ => Ok(None),
    }
}

/// An event-stream body as the SSE bytes of the Messages events it carries, so the Anthropic adapter's translation reads
/// it unchanged. A frame that cannot be read, or a stream that ends inside one, ends the stream with
/// [`ProviderError::Interrupted`].
pub fn event_stream_as_sse<S>(bytes: S) -> impl Stream<Item = Result<Bytes, ProviderError>> + Send
where
    S: Stream<Item = Result<Bytes, ProviderError>> + Send + Unpin + 'static,
{
    let mut bytes = bytes;
    async_stream::stream! {
        let mut decoder = Decoder::new();
        while let Some(item) = bytes.next().await {
            let raw = match item {
                Ok(raw) => raw,
                Err(error) => {
                    yield Err(error);
                    return;
                }
            };
            let Ok(messages) = decoder.feed(&raw) else {
                yield Err(ProviderError::Interrupted);
                return;
            };
            let mut out = Vec::new();
            for message in &messages {
                match message_event(message) {
                    Ok(Some(event)) => out.extend(event),
                    Ok(None) => {}
                    Err(error) => {
                        if !out.is_empty() {
                            yield Ok(Bytes::from(out));
                        }
                        yield Err(error);
                        return;
                    }
                }
            }
            if !out.is_empty() {
                yield Ok(Bytes::from(out));
            }
        }
        if decoder.has_partial() {
            yield Err(ProviderError::Interrupted);
        }
    }
}

/// A provider that serves Anthropic's models through Amazon Bedrock at `base_url`
/// (`https://bedrock-runtime.{region}.amazonaws.com`), with an Amazon Bedrock API key.
pub struct AnthropicBedrock {
    id: String,
    base_url: String,
    wires: Vec<Wire>,
    key: Option<String>,
    settings: BedrockSettings,
    target: ProviderTarget,
    client: reqwest::Client,
}

impl AnthropicBedrock {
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
        settings: BedrockSettings,
    ) -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(read_timeout)
            // Following a redirect would send the key elsewhere.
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
impl ModelProvider for AnthropicBedrock {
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
        UpstreamWire::AnthropicBedrock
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
        if model.is_empty() {
            return Err(ProviderError::Unsupported("a call with no model"));
        }
        let invoke = to_invoke_body(&body, &self.settings).map_err(ProviderError::Unsupported)?;
        let mut call = self
            .client
            .post(format!(
                "{}/model/{}/invoke-with-response-stream",
                self.base_url,
                model_segment(&model)
            ))
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .header(
                axum::http::header::ACCEPT,
                "application/vnd.amazon.eventstream",
            );
        for (name, value) in request.headers {
            call = call.header(name, value);
        }
        if let Some(key) = &self.key {
            let mut value = HeaderValue::from_str(&format!("Bearer {key}"))
                .map_err(|_| ProviderError::Unreachable)?;
            value.set_sensitive(true);
            call = call.header(axum::http::header::AUTHORIZATION, value);
        }
        let response = call
            .body(invoke.to_string())
            .send()
            .await
            .map_err(classify)?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let error_type = response
                .headers()
                .get("x-amzn-errortype")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let bytes = response.bytes().await.map_err(classify)?;
            let body = error_to_openai(error_type.as_deref(), &bytes);
            return Ok(UpstreamResponse {
                status,
                content_type: Some("application/json".to_owned()),
                transport: UpstreamTransport::Sse,
                retry_after: None,
                unreadable_usage: false,
                body: UpstreamBody::Full(Bytes::from(body.to_string())),
            });
        }
        let framed = response
            .bytes_stream()
            .map(|chunk| chunk.map_err(classify))
            .boxed();
        let sse: BoxStream<'static, Result<Bytes, ProviderError>> =
            event_stream_as_sse(framed).boxed();
        if streaming {
            Ok(UpstreamResponse {
                status,
                content_type: Some("text/event-stream".to_owned()),
                transport: UpstreamTransport::Sse,
                retry_after: None,
                unreadable_usage: false,
                body: UpstreamBody::Stream(
                    translated_chunks(sse, model, body, MessagesDecoder::new()).boxed(),
                ),
            })
        } else {
            let whole = collect_response(sse, &model, &body, MessagesDecoder::new()).await?;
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eventstream::encode;
    use futures_util::stream;

    fn chunk(event: &Value) -> Vec<u8> {
        let payload = json!({"bytes": STANDARD.encode(event.to_string())});
        encode(
            &[
                (":event-type", "chunk"),
                (":content-type", "application/json"),
                (":message-type", "event"),
            ],
            payload.to_string().as_bytes(),
        )
    }

    async fn sse_of(pieces: Vec<Vec<u8>>) -> (String, Option<ProviderError>) {
        let input = stream::iter(pieces.into_iter().map(|p| Ok(Bytes::from(p))));
        let mut out = String::new();
        let mut error = None;
        let mut sse = Box::pin(event_stream_as_sse(input));
        while let Some(item) = sse.next().await {
            match item {
                Ok(bytes) => out.push_str(std::str::from_utf8(&bytes).unwrap()),
                Err(e) => error = Some(e),
            }
        }
        (out, error)
    }

    #[test]
    fn a_region_is_checked_for_its_shape() {
        for good in [
            "us-east-1",
            "eu-central-2",
            "us-gov-west-1",
            "ap-southeast-4",
        ] {
            assert!(is_region(good), "{good}");
        }
        for bad in [
            "",
            "us-east",
            "US-EAST-1",
            "us_east_1",
            "useast1",
            "us-east-1a",
            "u-east-1",
            "us--1",
            "us-east-1/x",
        ] {
            assert!(!is_region(bad), "{bad}");
        }
    }

    #[test]
    fn the_model_id_stays_one_path_segment() {
        assert_eq!(
            model_segment("global.anthropic.example-model"),
            "global.anthropic.example-model"
        );
        assert_eq!(
            model_segment("anthropic.example-model-20250101-v1:0"),
            "anthropic.example-model-20250101-v1:0"
        );
        assert_eq!(
            model_segment(
                "arn:aws:bedrock:us-east-1:123456789012:inference-profile/us.anthropic.claude-x"
            ),
            "arn:aws:bedrock:us-east-1:123456789012:inference-profile%2Fus.anthropic.claude-x"
        );
        assert_eq!(model_segment("a b?#/.."), "a%20b%3F%23%2F..");
    }

    #[test]
    fn the_body_has_the_bedrock_version_and_no_model_or_stream() {
        let body = json!({"model": "global.anthropic.claude-x", "input": "hi", "stream": true, "max_output_tokens": 50});
        let invoke =
            to_invoke_body(body.as_object().unwrap(), &BedrockSettings::default()).unwrap();
        assert_eq!(invoke["anthropic_version"], "bedrock-2023-05-31");
        assert!(invoke.get("model").is_none());
        assert!(invoke.get("stream").is_none());
        assert_eq!(invoke["max_tokens"], 50);
        assert_eq!(invoke["messages"][0]["content"][0]["text"], "hi");
    }

    #[test]
    fn an_image_by_url_is_refused_and_a_base64_one_carried() {
        let by_url = json!({"model": "m", "input": [{"role": "user", "content": [
            {"type": "input_image", "image_url": "https://example.com/cat.png"}]}]});
        assert!(to_invoke_body(by_url.as_object().unwrap(), &BedrockSettings::default()).is_err());
        let inline = json!({"model": "m", "input": [{"role": "user", "content": [
            {"type": "input_image", "image_url": "data:image/png;base64,AAAA"}]}]});
        let invoke =
            to_invoke_body(inline.as_object().unwrap(), &BedrockSettings::default()).unwrap();
        assert_eq!(
            invoke["messages"][0]["content"][0]["source"]["type"],
            "base64"
        );
    }

    #[test]
    fn an_aws_error_becomes_openai_s_shape() {
        let header = error_to_openai(
            Some("ValidationException:http://internal.amazon.com/coral/com.amazon.bedrock/"),
            br#"{"message":"bad input"}"#,
        );
        assert_eq!(header["error"]["code"], "ValidationException");
        assert_eq!(header["error"]["message"], "bad input");
        let body = error_to_openai(
            None,
            br#"{"__type":"com.amazon#ThrottlingException","Message":"slow down"}"#,
        );
        assert_eq!(body["error"]["type"], "ThrottlingException");
        assert_eq!(body["error"]["message"], "slow down");
        let nothing = error_to_openai(None, b"<html>");
        assert_eq!(nothing["error"]["code"], "api_error");
    }

    #[tokio::test]
    async fn chunks_become_the_messages_events_they_carry() {
        let start = json!({"type": "message_start", "message": {"id": "msg_1"}});
        let delta = json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "a\nb"}});
        let mut stream = chunk(&start);
        stream.extend(chunk(&delta));
        // An event type the gateway does not read is skipped.
        stream.extend(encode(
            &[(":message-type", "event"), (":event-type", "other")],
            b"{}",
        ));
        let (sse, error) = sse_of(vec![stream[..7].to_vec(), stream[7..].to_vec()]).await;
        assert!(error.is_none());
        assert_eq!(sse, format!("data: {start}\n\ndata: {delta}\n\n"));
    }

    #[tokio::test]
    async fn pretty_printed_json_stays_one_data_line() {
        let pretty = b"{\n  \"type\": \"ping\"\r\n}";
        let payload = json!({"bytes": STANDARD.encode(pretty)});
        let frame = encode(
            &[(":message-type", "event"), (":event-type", "chunk")],
            payload.to_string().as_bytes(),
        );
        let (sse, _) = sse_of(vec![frame]).await;
        assert_eq!(sse, "data: {   \"type\": \"ping\"  }\n\n");
    }

    #[tokio::test]
    async fn an_exception_becomes_a_messages_error_event() {
        let frame = encode(
            &[
                (":exception-type", "throttlingException"),
                (":content-type", "application/json"),
                (":message-type", "exception"),
            ],
            br#"{"message":"Too many requests"}"#,
        );
        let (sse, error) = sse_of(vec![frame]).await;
        assert!(error.is_none());
        let data: Value = serde_json::from_str(sse.trim().strip_prefix("data: ").unwrap()).unwrap();
        assert_eq!(
            data,
            json!({"type": "error", "error": {"type": "throttlingException", "message": "Too many requests"}})
        );
        let mut decoder = MessagesDecoder::new();
        use crate::event::WireDecoder as _;
        let events = decoder.feed(data.to_string().as_bytes());
        assert!(matches!(
            events.as_slice(),
            [crate::event::Event::Failed { .. }]
        ));
    }

    #[tokio::test]
    async fn a_bad_frame_or_a_cut_one_interrupts_the_stream() {
        let good = chunk(&json!({"type": "ping"}));
        let mut bad = good.clone();
        let last = bad.len() - 1;
        bad[last] ^= 0xFF;
        let (sse, error) = sse_of(vec![good.clone(), bad]).await;
        assert_eq!(
            sse, "data: {\"type\":\"ping\"}\n\n",
            "what came before is kept"
        );
        assert_eq!(error, Some(ProviderError::Interrupted));
        let (_, error) = sse_of(vec![good[..good.len() - 2].to_vec()]).await;
        assert_eq!(error, Some(ProviderError::Interrupted));
        let not_base64 = encode(
            &[(":message-type", "event"), (":event-type", "chunk")],
            br#"{"bytes":"%%%"}"#,
        );
        let (_, error) = sse_of(vec![not_base64]).await;
        assert_eq!(error, Some(ProviderError::Interrupted));
    }
}

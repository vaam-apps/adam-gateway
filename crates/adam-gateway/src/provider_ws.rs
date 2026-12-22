//! The Responses WebSocket adapter (ADR-0058, amended 2026-12-02): the last hop, gateway to provider, over
//! OpenAI's Responses WebSocket mode instead of SSE. It hands the gateway the same [`Chunk`] stream as the
//! SSE adapter, so usage, the compact stream and the SSE answer cannot tell which transport answered.
//!
//! **One connection per call.** A connection keeps a connection-local cache of recent responses
//! (`previous_response_id`), runs at most 16 responses in flight and ends after 60 minutes. Sharing one
//! between callers would let a caller name another caller's response id, so a connection is never shared
//! between accounts, and the gateway keeps no state between calls (decisions row 332). A pool keyed by
//! account is a later step, if the handshake cost shows in the measurements.
//!
//! Facts about OpenAI's mode (read 2026-12-02): *verified*, <https://developers.openai.com/api/docs/guides/websocket-mode>:
//! the client sends `response.create` (the Create body without `stream` and `background`); the server
//! answers with the usual Responses events; `error` events carry `status` and an `error` object. *Verified*,
//! openai-python `main` (`_prepare_url` in `resources/responses/responses.py`, `_websocket_connection.py`):
//! the URL is the client's base URL with `http` turned into `ws` (else `wss`) and `/responses` appended,
//! and the bearer key is an ordinary `Authorization` header on the handshake. *Unverified*: the events
//! reference page (it was too large to read whole), the close codes (the guide lists none) and a call
//! against the live service (none was made).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::http::{HeaderValue, header};
use bytes::Bytes;
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

use crate::event::{Chunk, Event, decode_responses, kind_of};
use crate::provider::{
    CountAnswer, ModelProvider, OpenAiCompatible, ProviderError, ProviderTarget, ResponsesEndpoint,
    UpstreamBody, UpstreamRequest, UpstreamResponse, UpstreamTransport,
};
use crate::wire::Wire;

/// A frame over this is refused, as an SSE event is (`sse.rs`).
const MAX_FRAME: usize = 4 << 20;
/// The library's read buffer is 128 KiB per connection, and the write buffer another 128 KiB. A token stream
/// sends one small request and receives small frames, so a held stream keeps 8 KiB, not 256 KiB: the
/// per-stream memory budget is paid per open stream.
const READ_BUFFER: usize = 8 << 10;
/// The wait for the TCP connection, the TLS handshake and the upgrade together.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A provider that speaks the Responses WebSocket mode at `base_url`.
pub struct OpenAiWebSocket {
    id: String,
    url: String,
    wires: Vec<Wire>,
    key: Option<String>,
    target: ProviderTarget,
    read_timeout: Duration,
    connector: Option<Connector>,
    /// `websocket_then_sse`: where a refused upgrade goes. Nothing was sent when it is refused, so the
    /// call is neither billed nor generated twice.
    fallback: Option<OpenAiCompatible>,
    /// The HTTP adapter of the same provider for the calls that have no WebSocket form (the token count).
    counter: Option<OpenAiCompatible>,
    /// The base URL as the file gives it, for the best-effort `DELETE` of a stored response (an HTTP call, whatever the
    /// transport of a create).
    http_base: String,
    http: reqwest::Client,
    /// Whether the upstream keeps the responses it answers (`providers[].keepsResponses`, default `true`).
    keeps: bool,
}

/// What can stop the adapter from being built.
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    /// The base URL is not a URL an `http(s)` to `ws(s)` change can serve.
    #[error("the base URL cannot be used for a WebSocket")]
    Url,
    /// The TLS configuration could not be built.
    #[error("the TLS configuration could not be built")]
    Tls,
}

impl OpenAiWebSocket {
    /// A provider. `fallback` is the SSE adapter of the same provider for `websocket_then_sse`.
    ///
    /// # Errors
    /// [`BuildError`] when the URL or the TLS roots cannot be used.
    pub fn new(
        id: String,
        base_url: &str,
        wires: Vec<Wire>,
        key: Option<String>,
        genai_name: String,
        read_timeout: Duration,
        fallback: Option<OpenAiCompatible>,
    ) -> Result<Self, BuildError> {
        let http_base = base_url.trim_end_matches('/').to_owned();
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(read_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| BuildError::Tls)?;
        let mut url = reqwest::Url::parse(base_url).map_err(|_| BuildError::Url)?;
        let tls = url.scheme() == "https";
        url.set_scheme(if tls { "wss" } else { "ws" })
            .map_err(|()| BuildError::Url)?;
        let path = format!("{}/responses", url.path().trim_end_matches('/'));
        url.set_path(&path);
        let target = ProviderTarget {
            name: genai_name,
            address: url.host_str().unwrap_or_default().to_owned(),
            port: url.port_or_known_default().unwrap_or(0),
            transport: UpstreamTransport::WebSocket,
        };
        let connector = if tls { Some(connector()?) } else { None };
        Ok(Self {
            id,
            url: url.to_string(),
            wires,
            key,
            target,
            read_timeout,
            connector,
            fallback,
            counter: None,
            http_base,
            http,
            keeps: true,
        })
    }

    /// Say whether the upstream keeps the responses it answers, as
    /// [`OpenAiCompatible::with_keeps_responses`](crate::provider::OpenAiCompatible::with_keeps_responses) does.
    #[must_use]
    pub fn with_keeps_responses(mut self, keeps: bool) -> Self {
        self.keeps = keeps;
        self
    }

    /// The HTTP adapter of the same provider (with its `supports`), which answers the calls that have no
    /// WebSocket form: `POST /responses/input_tokens`.
    #[must_use]
    pub fn with_counter(mut self, counter: OpenAiCompatible) -> Self {
        self.counter = Some(counter);
        self
    }

    async fn connect(&self, request: &UpstreamRequest) -> Result<Socket, ProviderError> {
        let mut handshake = self
            .url
            .as_str()
            .into_client_request()
            .map_err(|_| ProviderError::Unreachable)?;
        for (name, value) in &request.headers {
            handshake.headers_mut().insert(name.clone(), value.clone());
        }
        if let Some(key) = &self.key {
            let mut value = HeaderValue::from_str(&format!("Bearer {key}"))
                .map_err(|_| ProviderError::Unreachable)?;
            value.set_sensitive(true);
            handshake.headers_mut().insert(header::AUTHORIZATION, value);
        }
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_FRAME))
            .max_frame_size(Some(MAX_FRAME))
            .read_buffer_size(READ_BUFFER)
            .write_buffer_size(0);
        let connecting = tokio_tungstenite::connect_async_tls_with_config(
            handshake,
            Some(config),
            true,
            self.connector.clone(),
        );
        match tokio::time::timeout(CONNECT_TIMEOUT, connecting).await {
            Err(_) => Err(ProviderError::Timeout),
            Ok(Ok((socket, _))) => Ok(socket),
            Ok(Err(WsError::Http(response))) => {
                // The status is the provider's, not a secret; the body may say more than we log.
                tracing::warn!(
                    provider = %self.id,
                    status = response.status().as_u16(),
                    "a provider refused the WebSocket upgrade"
                );
                Err(ProviderError::UpgradeRefused)
            }
            Ok(Err(_)) => Err(ProviderError::Unreachable),
        }
    }

    async fn call(&self, request: UpstreamRequest) -> Result<UpstreamResponse, ProviderError> {
        let Ok(Value::Object(mut body)) = serde_json::from_slice(&request.body) else {
            return Err(ProviderError::Unreachable);
        };
        let streaming = body.get("stream").and_then(Value::as_bool) == Some(true);
        // Streaming is implicit in this mode; `background` is not supported over it.
        body.remove("stream");
        body.remove("background");
        body.insert(
            "type".to_owned(),
            Value::String("response.create".to_owned()),
        );
        let create =
            serde_json::to_string(&Value::Object(body)).map_err(|_| ProviderError::Unreachable)?;

        let mut socket = self.connect(&request).await?;
        socket
            .send(Message::text(create))
            .await
            .map_err(|_| ProviderError::Interrupted)?;
        let timeout = self.read_timeout;
        let Some(first) = next_text(&mut socket, timeout).await? else {
            return Err(ProviderError::Interrupted);
        };
        // The provider's own refusal of the call, as an HTTP error status would be on the SSE wire.
        if let Some((status, error)) = refusal(&first) {
            close(socket).await;
            return Ok(UpstreamResponse {
                status,
                content_type: Some("application/json".to_owned()),
                transport: UpstreamTransport::WebSocket,
                retry_after: None,
                unreadable_usage: false,
                body: UpstreamBody::Full(Bytes::from(
                    serde_json::json!({"error": error}).to_string(),
                )),
            });
        }
        if !streaming {
            return whole(socket, first, timeout).await;
        }
        let stream = async_stream::stream! {
            let mut text = first;
            loop {
                let chunk = chunk_of(&text);
                let terminal = chunk.events.iter().any(Event::is_terminal);
                yield Ok(chunk);
                if terminal {
                    close(socket).await;
                    return;
                }
                match next_text(&mut socket, timeout).await {
                    Ok(Some(next)) => text = next,
                    // The socket closed before the answer ended: cut off, not finished.
                    Ok(None) => {
                        yield Err(ProviderError::Interrupted);
                        return;
                    }
                    Err(error) => {
                        yield Err(error);
                        return;
                    }
                }
            }
        };
        Ok(UpstreamResponse {
            status: 200,
            content_type: Some("text/event-stream".to_owned()),
            transport: UpstreamTransport::WebSocket,
            retry_after: None,
            unreadable_usage: false,
            body: UpstreamBody::Stream(stream.boxed()),
        })
    }
}

/// A caller that did not ask for a stream gets the whole `response`, as the SSE wire's JSON answer.
async fn whole(
    mut socket: Socket,
    first: String,
    timeout: Duration,
) -> Result<UpstreamResponse, ProviderError> {
    let mut text = first;
    loop {
        let event = decode_responses(text.as_bytes());
        if event.is_terminal() {
            close(socket).await;
            let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let (status, body) = match value.get("response") {
                Some(response) => (200, response.to_string()),
                // An `error` frame after the first one: the provider's own status, as `refusal` reads it on the first.
                None => match refusal(&text) {
                    Some((status, error)) => {
                        (status, serde_json::json!({"error": error}).to_string())
                    }
                    None => (
                        502,
                        serde_json::json!({"error": value.get("error")}).to_string(),
                    ),
                },
            };
            return Ok(UpstreamResponse {
                status,
                content_type: Some("application/json".to_owned()),
                transport: UpstreamTransport::WebSocket,
                retry_after: None,
                unreadable_usage: false,
                body: UpstreamBody::Full(Bytes::from(body)),
            });
        }
        match next_text(&mut socket, timeout).await? {
            Some(next) => text = next,
            None => return Err(ProviderError::Interrupted),
        }
    }
}

/// An `error` event with an HTTP-like `status` as the first thing a call gets.
fn refusal(text: &str) -> Option<(u16, Value)> {
    let value: Value = serde_json::from_str(text).ok()?;
    if value.get("type").and_then(Value::as_str) != Some("error") {
        return None;
    }
    let status = u16::try_from(value.get("status")?.as_u64()?).ok()?;
    (400..600)
        .contains(&status)
        .then(|| (status, value.get("error").cloned().unwrap_or(Value::Null)))
}

/// One frame as a chunk: the SSE rendering of the event (so a Responses SSE front door writes what the
/// SSE adapter would have passed through) and the event.
fn chunk_of(text: &str) -> Chunk {
    let mut raw = String::with_capacity(text.len() + 32);
    if let Some(kind) = kind_of(text.as_bytes()) {
        raw.push_str("event: ");
        raw.push_str(&kind);
        raw.push('\n');
    }
    for line in text.split('\n') {
        raw.push_str("data: ");
        raw.push_str(line.strip_suffix('\r').unwrap_or(line));
        raw.push('\n');
    }
    raw.push('\n');
    Chunk {
        raw: Bytes::from(raw),
        events: vec![decode_responses(text.as_bytes())],
    }
}

/// The next text frame; `None` when the peer closed. Control frames are the library's; a binary frame
/// is not part of the mode and is skipped.
async fn next_text(
    socket: &mut Socket,
    timeout: Duration,
) -> Result<Option<String>, ProviderError> {
    loop {
        match tokio::time::timeout(timeout, socket.next()).await {
            Err(_) => return Err(ProviderError::Timeout),
            Ok(None | Some(Ok(Message::Close(_)))) => return Ok(None),
            Ok(Some(Err(_))) => return Err(ProviderError::Interrupted),
            Ok(Some(Ok(Message::Text(text)))) => return Ok(Some(text.as_str().to_owned())),
            Ok(Some(Ok(_))) => {}
        }
    }
}

async fn close(mut socket: Socket) {
    let _ = tokio::time::timeout(Duration::from_secs(1), socket.close(None)).await;
}

/// The TLS connector, with an explicit crypto provider: the process has more than one linked, so the
/// library's default would panic.
fn connector() -> Result<Connector, BuildError> {
    // rustls deprecates the ring provider (no post-quantum groups); moving to aws-lc-rs is a separate decision.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| BuildError::Tls)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Connector::Rustls(Arc::new(config)))
}

#[async_trait]
impl ModelProvider for OpenAiWebSocket {
    fn id(&self) -> &str {
        &self.id
    }

    fn speaks(&self, wire: Wire) -> bool {
        self.wires.contains(&wire)
    }

    fn target(&self) -> &ProviderTarget {
        &self.target
    }

    /// An optional endpoint is an HTTP call, so only the SSE fallback can serve it.
    fn supports(&self, endpoint: ResponsesEndpoint) -> bool {
        self.fallback
            .as_ref()
            .is_some_and(|fallback| fallback.supports(endpoint))
    }

    fn keeps_responses(&self) -> bool {
        self.keeps && self.wires.contains(&Wire::Responses)
    }

    async fn delete_response(&self, id: &str) -> Result<(), ProviderError> {
        crate::provider::delete_upstream(&self.http, &self.http_base, self.key.as_deref(), id).await
    }

    async fn send(
        &self,
        wire: Wire,
        request: UpstreamRequest,
    ) -> Result<UpstreamResponse, ProviderError> {
        if request.endpoint.is_some() {
            return match &self.fallback {
                Some(fallback) => fallback.send(wire, request).await,
                None => Err(ProviderError::Unsupported(
                    "an optional Responses endpoint needs HTTP, and this provider is WebSocket only",
                )),
            };
        }
        match self.call(request.clone()).await {
            Err(ProviderError::UpgradeRefused) if self.fallback.is_some() => {
                let Some(fallback) = &self.fallback else {
                    return Err(ProviderError::UpgradeRefused);
                };
                fallback.send(wire, request).await
            }
            other => other,
        }
    }

    async fn count_input_tokens(
        &self,
        request: UpstreamRequest,
    ) -> Result<Option<CountAnswer>, ProviderError> {
        match self.counter.as_ref().or(self.fallback.as_ref()) {
            Some(http) => http.count_input_tokens(request).await,
            None => Ok(None),
        }
    }
}

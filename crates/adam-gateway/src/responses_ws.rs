//! The Responses WebSocket mode, served downstream (ADR-AG-0002): `GET {openai}/responses` with an upgrade.
//!
//! The caller is known **before** the upgrade (no identity is a plain `401`, no upgrade). Each client text frame is
//! a JSON event. `response.create` runs as a `POST` create does, through [`forward`]: the same catalogue, limits,
//! budget, provider call and usage event (operation `responses`), always streamed upstream. The events of the
//! answer go back as JSON text frames in OpenAI's shape, the `data:` of the SSE the gateway would have written.
//! Creates on one socket run one at a time, in order.
//!
//! A refusal (model, limit, budget, provider) is an `error` event and the socket stays open. The socket closes
//! after [`WebsocketSettings::idle_timeout`] with no frame and nothing running, at
//! [`WebsocketSettings::max_lifetime`], and on a frame over [`WebsocketSettings::max_message_bytes`] (close code
//! 1009).
//!
//! `previous_response_id`: with `responses.store` configured, a create goes through the store as a `POST` create does
//! (ADR-AG-0001): the id is looked up under the caller's account (another account's id is an `error` event with code
//! `response_not_found`), the history goes into `input`, and the answer is stored unless the create says
//! `store: false`. A connection-local cache of the last responses of this socket (ADR-AG-0002) carries the
//! conversation of a `store: false` response, which the store never sees, and of every response when no store is
//! configured. It is dropped with the socket. Without a store, an id the cache does not hold is forwarded as `POST`
//! forwards it. **No frame's content is ever logged.**

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Extension;
use axum::extract::State;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use futures_util::stream::SplitSink;
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};

use crate::api::{Answer, Gateway, MAX_BODY, Stateful, admit, dispatch, forward};
use crate::error::GatewayError;
use crate::event::kind_of;
use crate::identity::Caller;
use crate::provider::ProviderError;
use crate::signed_agents::SignedCall;
use crate::sse::SseReader;
use crate::telemetry::{Outcome, Telemetry};
use crate::tokens::ResponseMeta;
use crate::wire::Wire;

/// How many creates wait behind the running one. A client that sends more is held back by the socket itself.
const QUEUE: usize = 16;
/// The responses a socket remembers for `previous_response_id`, at most.
const CACHE_ENTRIES: usize = 8;
/// The most bytes (JSON) the remembered responses of one socket hold. One over it is not remembered.
const CACHE_BYTES: usize = 64 << 20;

/// `responses.websocket`, resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebsocketSettings {
    /// A socket with no frame from the client and no response running for this long is closed.
    pub idle_timeout: Duration,
    /// The largest frame, bytes. A larger one is refused with `message_too_large` and the socket closes (1009).
    pub max_message_bytes: usize,
    /// The longest a socket lives (OpenAI's 60 minutes). Not a file setting.
    pub max_lifetime: Duration,
}

impl WebsocketSettings {
    /// The default idle timeout: five minutes.
    pub const DEFAULT_IDLE: Duration = Duration::from_secs(5 * 60);
    /// The lifetime of a socket, as OpenAI's: 60 minutes.
    pub const MAX_LIFETIME: Duration = Duration::from_secs(60 * 60);
}

impl Default for WebsocketSettings {
    fn default() -> Self {
        Self {
            idle_timeout: Self::DEFAULT_IDLE,
            max_message_bytes: MAX_BODY,
            max_lifetime: Self::MAX_LIFETIME,
        }
    }
}

type Sink = Arc<Mutex<SplitSink<WebSocket, Message>>>;

/// Why a socket ended. A metric label (`reason`), so a fixed word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ended {
    /// The client closed, or the connection dropped.
    Client,
    /// No frame for the idle timeout.
    Idle,
    /// The 60-minute limit.
    Lifetime,
    /// A frame over the size limit.
    TooLarge,
    /// The transport failed.
    Error,
}

impl Ended {
    fn as_str(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Idle => "idle",
            Self::Lifetime => "lifetime",
            Self::TooLarge => "too_large",
            Self::Error => "error",
        }
    }
}

/// An `error` event in OpenAI's WebSocket shape.
pub(crate) fn error_event(
    status: u16,
    kind: &str,
    code: &str,
    message: &str,
    param: Option<&str>,
) -> Value {
    json!({"type": "error", "status": status,
        "error": {"type": kind, "code": code, "message": message, "param": param}})
}

/// The handler of `GET {openai}/responses`. The caller is read from the upgrade request's headers (or from the
/// signed-agent path's outcome) **before** the upgrade; without one the answer is the `401` of `POST`.
pub(crate) async fn upgrade(
    State(gateway): State<Arc<Gateway>>,
    signed: Option<Extension<SignedCall>>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let on_signed_path = signed.is_some();
    let caller = match signed {
        Some(Extension(SignedCall(outcome))) => outcome.map_err(GatewayError::Signed),
        None => gateway
            .identity
            .caller(&headers)
            .await
            .map_err(|_| GatewayError::MissingIdentity),
    };
    let mut caller = match caller {
        Ok(caller) => caller,
        Err(error) => return error.into_response(),
    };
    // The orchestrator is asked once for each request, and a socket stays open for hours: a person who left the project would go
    // on at its owner's cost. A project call is a request of its own.
    if caller.project.is_some() {
        return GatewayError::Signed(crate::signed_agents::SignedRefusal::ProjectRefused)
            .into_response();
    }
    // The calls of this socket are signed calls only when the upgrade was: otherwise the caller has no person, whatever the edge's
    // headers said, and a person's own model is an unknown name on every message.
    if !on_signed_path {
        caller.person_id = None;
    }
    let upgrade = match upgrade {
        Ok(upgrade) => upgrade,
        Err(rejection) => return rejection.into_response(),
    };
    let settings = gateway.websocket;
    upgrade
        .max_message_size(settings.max_message_bytes)
        .max_frame_size(settings.max_message_bytes)
        .on_upgrade(move |socket| serve(socket, gateway, caller, headers))
}

/// One socket, from the upgrade to the close.
async fn serve(socket: WebSocket, gateway: Arc<Gateway>, caller: Caller, headers: HeaderMap) {
    let settings = gateway.websocket;
    gateway.telemetry.websocket_opened();
    let (sink, stream) = socket.split();
    let sink: Sink = Arc::new(Mutex::new(sink));
    let (queue, waiting) = mpsc::channel::<Value>(QUEUE);
    let busy = Arc::new(AtomicUsize::new(0));
    let worker = tokio::spawn(work(
        waiting,
        Arc::clone(&sink),
        Arc::clone(&gateway),
        headers,
        caller,
        Arc::clone(&busy),
    ));
    let read = read_frames(
        stream,
        &sink,
        queue,
        &busy,
        settings,
        gateway.telemetry.clone(),
    );
    let ended = match tokio::time::timeout(settings.max_lifetime, read).await {
        Ok(ended) => ended,
        Err(_) => {
            emit(
                &sink,
                &error_event(
                    400,
                    "invalid_request_error",
                    "websocket_connection_limit_reached",
                    "The connection reached its time limit. Open a new connection to continue.",
                    None,
                ),
            )
            .await;
            Ended::Lifetime
        }
    };
    // A response still running is cut here: its stream drops, and what the provider counted is metered.
    worker.abort();
    let (code, reason) = match ended {
        Ended::TooLarge => (1009, "message too large"),
        Ended::Idle => (1000, "idle timeout"),
        Ended::Lifetime => (1000, "connection limit reached"),
        Ended::Error => (1011, "error"),
        Ended::Client => (1000, ""),
    };
    {
        let mut sink = sink.lock().await;
        // A peer that is gone cannot be told; nothing is left to do about it.
        let _ = sink
            .send(Message::Close(Some(CloseFrame {
                code,
                reason: reason.into(),
            })))
            .await;
        let _ = sink.close().await;
    }
    gateway.telemetry.websocket_closed(ended.as_str());
}

/// Read the client's frames until the socket ends. A `response.create` goes to the worker's queue; everything
/// else is answered here at once.
async fn read_frames(
    mut stream: futures_util::stream::SplitStream<WebSocket>,
    sink: &Sink,
    queue: mpsc::Sender<Value>,
    busy: &AtomicUsize,
    settings: WebsocketSettings,
    telemetry: Telemetry,
) -> Ended {
    loop {
        let next = match tokio::time::timeout(settings.idle_timeout, stream.next()).await {
            Ok(next) => next,
            Err(_) if busy.load(Ordering::Acquire) > 0 => continue,
            Err(_) => return Ended::Idle,
        };
        let frame = match next {
            None | Some(Ok(Message::Close(_))) => return Ended::Client,
            Some(Ok(frame)) => frame,
            Some(Err(error)) => {
                // The transport refuses a frame over the limit before the gateway sees it.
                if error.to_string().contains("too long") {
                    return too_large(sink, &telemetry).await;
                }
                return Ended::Error;
            }
        };
        let text = match frame {
            Message::Text(text) => text,
            Message::Ping(_) | Message::Pong(_) => continue,
            Message::Binary(_) => {
                telemetry.websocket_frame_refused("invalid_json");
                emit(
                    sink,
                    &error_event(
                        400,
                        "invalid_request_error",
                        "invalid_json",
                        "A frame is a JSON text frame; a binary frame is not accepted.",
                        None,
                    ),
                )
                .await;
                continue;
            }
            Message::Close(_) => return Ended::Client,
        };
        if text.len() > settings.max_message_bytes {
            return too_large(sink, &telemetry).await;
        }
        let Ok(event) = serde_json::from_str::<Value>(text.as_str()) else {
            telemetry.websocket_frame_refused("invalid_json");
            emit(
                sink,
                &error_event(
                    400,
                    "invalid_request_error",
                    "invalid_json",
                    "The frame is not valid JSON.",
                    None,
                ),
            )
            .await;
            continue;
        };
        if !event.is_object() {
            telemetry.websocket_frame_refused("invalid_json");
            emit(
                sink,
                &error_event(
                    400,
                    "invalid_request_error",
                    "invalid_json",
                    "The frame is not a JSON object.",
                    None,
                ),
            )
            .await;
            continue;
        }
        if event.get("type").and_then(Value::as_str) != Some("response.create") {
            telemetry.websocket_frame_refused("unknown_event_type");
            emit(
                sink,
                &error_event(
                    400,
                    "invalid_request_error",
                    "unknown_event_type",
                    "The event type is not one this connection takes. Send `response.create`.",
                    Some("type"),
                ),
            )
            .await;
            continue;
        }
        busy.fetch_add(1, Ordering::AcqRel);
        if queue.send(event).await.is_err() {
            busy.fetch_sub(1, Ordering::AcqRel);
            return Ended::Error;
        }
    }
}

/// A frame over the limit: the `error` event, then the caller closes with 1009.
async fn too_large(sink: &Sink, telemetry: &Telemetry) -> Ended {
    telemetry.websocket_frame_refused("message_too_large");
    emit(
        sink,
        &error_event(
            400,
            "invalid_request_error",
            "message_too_large",
            "The frame is larger than this connection takes.",
            None,
        ),
    )
    .await;
    Ended::TooLarge
}

/// One JSON text frame. `false` when the peer is gone.
async fn emit(sink: &Sink, event: &Value) -> bool {
    emit_text(sink, event.to_string()).await
}

async fn emit_text(sink: &Sink, text: String) -> bool {
    sink.lock()
        .await
        .send(Message::Text(text.into()))
        .await
        .is_ok()
}

/// What a socket remembers of its last responses: the conversation up to each response's end (the input items,
/// then the output items), by response id. Bounded in count and in bytes.
#[derive(Default)]
struct Remembered {
    entries: VecDeque<(String, Vec<Value>, usize)>,
    bytes: usize,
}

impl Remembered {
    fn get(&self, id: &str) -> Option<&Vec<Value>> {
        self.entries
            .iter()
            .find(|(held, _, _)| held == id)
            .map(|(_, items, _)| items)
    }

    fn put(&mut self, id: String, items: Vec<Value>) {
        let size = serde_json::to_vec(&items).map_or(usize::MAX, |bytes| bytes.len());
        if let Some(at) = self.entries.iter().position(|(held, _, _)| *held == id)
            && let Some((_, _, old)) = self.entries.remove(at)
        {
            self.bytes -= old;
        }
        if size > CACHE_BYTES {
            return;
        }
        self.entries.push_back((id, items, size));
        self.bytes += size;
        while self.entries.len() > CACHE_ENTRIES || self.bytes > CACHE_BYTES {
            match self.entries.pop_front() {
                Some((_, _, old)) => self.bytes -= old,
                None => break,
            }
        }
    }
}

/// The input of a create as a list of items (a string is one user message).
fn input_items(input: Option<&Value>) -> Vec<Value> {
    match input {
        Some(Value::Array(items)) => items.clone(),
        Some(Value::String(text)) => vec![json!({"role": "user", "content": text})],
        _ => Vec::new(),
    }
}

/// Runs the creates of one socket, one after the other.
async fn work(
    mut waiting: mpsc::Receiver<Value>,
    sink: Sink,
    gateway: Arc<Gateway>,
    headers: HeaderMap,
    caller: Caller,
    busy: Arc<AtomicUsize>,
) {
    let mut remembered = Remembered::default();
    while let Some(event) = waiting.recv().await {
        let alive = create(&gateway, &headers, &caller, event, &mut remembered, &sink).await;
        busy.fetch_sub(1, Ordering::AcqRel);
        if !alive {
            return;
        }
    }
}

/// One `response.create`. `false` when the peer is gone.
async fn create(
    gateway: &Arc<Gateway>,
    headers: &HeaderMap,
    caller: &Caller,
    mut event: Value,
    remembered: &mut Remembered,
    sink: &Sink,
) -> bool {
    let Some(body) = event.as_object_mut() else {
        return true;
    };
    body.remove("type");
    // The mode is a stream: the field is implicit, whatever the client wrote.
    body.remove("stream");
    let background = body.get("background");
    // A value that is not a boolean is refused, so no spelling of it reaches a provider.
    if background.is_some_and(|v| !v.is_null() && !v.is_boolean()) {
        gateway.telemetry.websocket_frame_refused("invalid_request");
        return emit(
            sink,
            &error_event(
                400,
                "invalid_request_error",
                "invalid_request",
                "`background` must be true or false.",
                Some("background"),
            ),
        )
        .await;
    }
    if background == Some(&Value::Bool(true)) {
        gateway
            .telemetry
            .websocket_frame_refused("background_not_supported");
        return emit(
            sink,
            &error_event(
                400,
                "invalid_request_error",
                "background_not_supported",
                "`background` is not supported in WebSocket mode.",
                Some("background"),
            ),
        )
        .await;
    }
    // The conversation so far: what this socket remembers of the previous response, then the new input.
    let mut conversation = Vec::new();
    let previous = body
        .get("previous_response_id")
        .and_then(Value::as_str)
        .and_then(|id| remembered.get(id))
        .cloned();
    let emulated = previous.is_some();
    if let Some(items) = previous {
        conversation = items;
        body.remove("previous_response_id");
    }
    conversation.extend(input_items(body.get("input")));
    if emulated {
        body.insert("input".to_owned(), Value::Array(conversation.clone()));
    }

    // The store keeps every response but a `store: false` one, so only that one (and, with no store, every one) is
    // remembered here.
    let store_configured = gateway.responses.is_some();
    let remember_here =
        !store_configured || body.get("store").and_then(Value::as_bool) == Some(false);

    let mut obs = gateway.telemetry.begin(headers, Wire::Responses);
    let asked = event;
    let signed = Some(SignedCall(Ok(caller.clone())));
    let result = if store_configured {
        // The store's path, as a `POST` create takes it. The history always goes into `input` (never the id upstream),
        // so the conversation this socket remembers of a `store: false` response is whole.
        match admit(gateway, headers, signed, Stateful::EmulateOnly, || {
            Ok(asked.into())
        })
        .await
        {
            Ok(admitted) => {
                conversation = input_items(admitted.request().get("input"));
                dispatch(
                    gateway,
                    headers,
                    admitted,
                    Wire::Responses.operation(),
                    true,
                    None,
                    &mut obs,
                )
                .await
            }
            Err(error) => Err(error),
        }
    } else {
        forward(
            gateway,
            headers,
            signed,
            Wire::Responses.operation(),
            true,
            &mut obs,
            || Ok(asked.into()),
        )
        .await
    };
    let answer = match result {
        Ok((answer, _entry)) => answer,
        Err(error) => {
            // A refusal before any answer: the spans end here, with the status the caller would have seen.
            std::mem::take(&mut obs).finish(&Outcome {
                status: error.status().as_u16(),
                error_type: Some(error.code().to_owned()),
                meta: ResponseMeta::default(),
            });
            return emit(sink, &error.ws_event()).await;
        }
    };
    match answer {
        Answer::Full { status, body, .. } => {
            let parsed = serde_json::from_slice::<Value>(&body).ok();
            if status.is_success() {
                // A whole JSON answer to a streamed call: it is the response, completed.
                let Some(response) = parsed else {
                    return emit(
                        sink,
                        &GatewayError::Upstream(ProviderError::Interrupted).ws_event(),
                    )
                    .await;
                };
                if remember_here {
                    remember(remembered, conversation, &response);
                }
                emit(
                    sink,
                    &json!({"type": "response.completed", "response": response}),
                )
                .await
            } else {
                emit(sink, &provider_error(status.as_u16(), parsed.as_ref())).await
            }
        }
        Answer::Stream { chunks, .. } => {
            // The last event carries the call's `billing_id` in its `usage`.
            let mut chunks = chunks.stamping_raw();
            let mut reader = SseReader::new();
            let mut ended = false;
            let mut finished: Option<Value> = None;
            while let Some(item) = chunks.next().await {
                let chunk = match item {
                    Ok(chunk) => chunk,
                    Err(error) => {
                        return emit(sink, &GatewayError::Upstream(error).ws_event()).await;
                    }
                };
                let last = chunk.events.iter().any(crate::event::Event::is_terminal);
                ended |= last;
                for data in reader.feed(&chunk.raw) {
                    if last {
                        finished = finished.or_else(|| completed(&data));
                    }
                    if !forward_event(sink, data).await {
                        return false;
                    }
                }
            }
            for data in reader.finish() {
                if ended {
                    finished = finished.or_else(|| completed(&data));
                }
                if !forward_event(sink, data).await {
                    return false;
                }
            }
            // The usage event is written when the stream is dropped, so drop it before the next create runs.
            drop(chunks);
            if let Some(response) = finished
                && remember_here
            {
                remember(remembered, conversation, &response);
            }
            if ended {
                true
            } else {
                // The provider stopped without an end: the client would wait for one.
                emit(
                    sink,
                    &GatewayError::Upstream(ProviderError::Interrupted).ws_event(),
                )
                .await
            }
        }
    }
}

/// Send one event of the answer as a text frame. Anything that is not a JSON object (`[DONE]`, a comment) is
/// not an event of this mode and is dropped. `false` when the peer is gone.
async fn forward_event(sink: &Sink, data: Vec<u8>) -> bool {
    if data.first() != Some(&b'{') {
        return true;
    }
    match String::from_utf8(data) {
        Ok(text) => emit_text(sink, text).await,
        Err(_) => true,
    }
}

/// The `response` of a `response.completed` or `response.incomplete` event.
fn completed(data: &[u8]) -> Option<Value> {
    match kind_of(data).as_deref() {
        Some("response.completed" | "response.incomplete") => serde_json::from_slice::<Value>(data)
            .ok()?
            .get_mut("response")
            .map(Value::take),
        _ => None,
    }
}

/// Remember a response under its id: the conversation, then its output items.
fn remember(remembered: &mut Remembered, mut conversation: Vec<Value>, response: &Value) {
    let Some(id) = response.get("id").and_then(Value::as_str) else {
        return;
    };
    if let Some(Value::Array(output)) = response.get("output") {
        conversation.extend(output.iter().cloned());
    }
    remembered.put(id.to_owned(), conversation);
}

/// A provider's own error, as an `error` event: its status, and the four fields of OpenAI's error object it gave.
fn provider_error(status: u16, body: Option<&Value>) -> Value {
    let error = body.and_then(|body| body.get("error"));
    let field = |name: &str| error.and_then(|e| e.get(name)).and_then(Value::as_str);
    let message = field("message").unwrap_or("The model provider refused the call.");
    let kind = field("type").unwrap_or("upstream_error");
    let code = error.and_then(|e| e.get("code")).and_then(|c| {
        c.as_str()
            .map(str::to_owned)
            .or_else(|| c.as_i64().map(|n| n.to_string()))
    });
    json!({"type": "error", "status": status,
        "error": {"type": kind, "code": code, "message": message, "param": field("param")}})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remembered_response_is_found_by_id_and_the_oldest_goes_first() {
        let mut remembered = Remembered::default();
        for n in 0..(CACHE_ENTRIES + 2) {
            remembered.put(format!("r{n}"), vec![json!({"n": n})]);
        }
        assert!(remembered.get("r0").is_none());
        assert!(remembered.get("r1").is_none());
        assert_eq!(remembered.get("r2"), Some(&vec![json!({"n": 2})]));
        // The same id again replaces, never duplicates.
        remembered.put("r2".to_owned(), vec![json!({"n": 99})]);
        assert_eq!(remembered.get("r2"), Some(&vec![json!({"n": 99})]));
        assert_eq!(remembered.entries.len(), CACHE_ENTRIES);
    }

    #[test]
    fn a_string_input_is_one_user_message() {
        assert_eq!(
            input_items(Some(&json!("hi"))),
            vec![json!({"role": "user", "content": "hi"})]
        );
        assert!(input_items(None).is_empty());
    }

    #[test]
    fn a_refusal_is_an_error_event_with_the_http_status() {
        let event = GatewayError::ModelNotFound("x".into()).ws_event();
        assert_eq!(event["type"], "error");
        assert_eq!(event["status"], 404);
        assert_eq!(event["error"]["code"], "model_not_found");
        assert_eq!(event["error"]["param"], "model");
    }
}

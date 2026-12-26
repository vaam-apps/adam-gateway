//! Background responses and their cancel (ADR-AG-0001, decisions 7 and 8).
//!
//! `background: true` on a create stores the response `queued`, answers at once, and runs the call in a task of this
//! replica, whatever the upstream speaks. The task streams the call to its end. It writes each event to a capped event log
//! in the response store, a heartbeat every second or so, and the final object. It meters exactly as a create does
//! (`operation` `responses`): the call goes through the same [`dispatch`](crate::api).
//!
//! A reader (`GET {openai}/responses/{id}`) sees the stored state. A response whose heartbeat is older than
//! `responses.background.staleAfter` reads as `failed` (`server_error`) and is written so: a replica that stopped leaves no
//! response `in_progress` for ever. `GET …?stream=true&starting_after=N` replays the event log from the event after `N`, then
//! follows it to the end, as SSE.
//!
//! A cancel (`POST {openai}/responses/{id}/cancel`) sets a flag in the store. The task looks at the flag on every chunk (at
//! most twenty times a second) and every tick, drops the upstream stream, which meters the tokens the provider counted so
//! far, and writes `cancelled`.
//!
//! **A stop.** When the server stops taking calls, [`Background::stop`] gives the running tasks
//! `responses.background.drainOnStop` to end. It then stops the rest as a cancel does: each drops its upstream stream, which
//! meters what the provider counted, and writes `failed` (`server_error`) at once, before `main` flushes the debits. Readers
//! don't wait `staleAfter` for it. A crash still leaves that to `staleAfter`.
//!
//! **The event log.** Event `k` (counting from 0) is the log's `sequence_number` for `starting_after`. The log keeps the first
//! `responses.background.maxEvents` events. Past them it drops only the deltas: it keeps the other events (an item's `added`
//! and `done`, whose `done` carries the item's whole text) for [`EVENTS_PAST_THE_CAP`] more, and the terminal one whatever
//! the cap. A follower always sees each item whole and the end; the final object carries the whole answer either way.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Body;
use axum::extract::{Extension, Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::api::{Admitted, Answer, Gateway, dispatch};
use crate::error::GatewayError;
use crate::responses::{Keep, reader};
use crate::signed_agents::SignedCall;
use crate::sse::SseReader;
use crate::store::{Marker, ResponseStore, StoredResponse, new_response_id, valid_response_id};
use crate::telemetry::{CallObs, Outcome};
use crate::tokens::ResponseMeta;
use crate::wire::Wire;

/// The default of `responses.background.maxRunning`: background tasks one replica runs at once.
pub const DEFAULT_MAX_RUNNING: usize = 64;

/// The default of `responses.background.staleAfter`.
pub const DEFAULT_STALE_AFTER: Duration = Duration::from_secs(30);

/// The default of `responses.background.maxEvents`: events one response keeps in its log (plus the terminal one).
pub const DEFAULT_MAX_EVENTS: usize = 5000;

/// The default of `responses.background.drainOnStop`.
pub const DEFAULT_DRAIN_ON_STOP: Duration = Duration::from_secs(5);

/// After the drain, how long a stop waits for the stopped tasks to write `failed`.
const STOP_WAIT: Duration = Duration::from_secs(3);

/// Past `maxEvents`, how many more events that are not deltas the log keeps (each output item has five or so).
pub const EVENTS_PAST_THE_CAP: usize = 1000;

/// How long a cancel waits for the task to write `cancelled` before it answers with what the store holds.
const CANCEL_WAIT: Duration = Duration::from_secs(3);

/// How often a follower of the log looks again when it has seen everything.
const FOLLOW_POLL: Duration = Duration::from_millis(100);

/// How many looks in a row a follower of a finished response waits for the terminal event, before it writes one itself.
const FOLLOW_GRACE_POLLS: u32 = 10;

/// At most this often the task reads the cancel flag because of a chunk (it also reads it at every tick).
const CHUNK_CHECK: Duration = Duration::from_millis(50);

/// `responses.background`, resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackgroundSettings {
    /// The most tasks one replica runs at once. Above it a create answers 429 `background_capacity`.
    pub max_running: usize,
    /// A heartbeat older than this means the task is gone.
    pub stale_after: Duration,
    /// The most events one response keeps in its log, the terminal event aside.
    pub max_events: usize,
    /// On a stop, how long the running tasks get to end before they are stopped.
    pub drain_on_stop: Duration,
}

impl Default for BackgroundSettings {
    fn default() -> Self {
        Self {
            max_running: DEFAULT_MAX_RUNNING,
            stale_after: DEFAULT_STALE_AFTER,
            max_events: DEFAULT_MAX_EVENTS,
            drain_on_stop: DEFAULT_DRAIN_ON_STOP,
        }
    }
}

/// The tasks this replica runs.
pub struct Background {
    settings: BackgroundSettings,
    running: Arc<AtomicUsize>,
    stopping: watch::Sender<bool>,
}

impl Background {
    /// A replica that runs no task yet.
    #[must_use]
    pub fn new(settings: BackgroundSettings) -> Self {
        Self {
            settings,
            running: Arc::new(AtomicUsize::new(0)),
            stopping: watch::channel(false).0,
        }
    }

    /// The settings.
    #[must_use]
    pub fn settings(&self) -> BackgroundSettings {
        self.settings
    }

    /// How many tasks run now.
    #[must_use]
    pub fn running(&self) -> usize {
        self.running.load(Ordering::Acquire)
    }

    /// The server has stopped taking calls: give the running tasks `drainOnStop` to end, then stop the rest. Each stopped
    /// task drops its upstream stream (which meters what the provider counted) and writes `failed`. Returns how many were
    /// stopped. Call it before the debits are flushed, so their debits are in the queue.
    pub async fn stop(&self) -> usize {
        let deadline = Instant::now() + self.settings.drain_on_stop;
        while self.running() > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let stopped = self.running();
        if stopped == 0 {
            return 0;
        }
        tracing::warn!(
            current = stopped,
            "the server is stopping: background responses still running are stopped and written as failed"
        );
        self.stopping.send_replace(true);
        let deadline = Instant::now() + STOP_WAIT;
        while self.running() > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        stopped
    }

    fn try_acquire(&self) -> Option<Permit> {
        let max = self.settings.max_running;
        self.running
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < max).then_some(n + 1)
            })
            .ok()
            .map(|_| Permit(Arc::clone(&self.running)))
    }
}

impl Default for Background {
    fn default() -> Self {
        Self::new(BackgroundSettings::default())
    }
}

/// A place among the tasks of this replica, given back when it is dropped.
pub struct Permit(Arc<AtomicUsize>);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Whether the create, as parsed and as it will be sent, says `background: true`. Absent, `null` and `false` say no;
/// anything that is not a boolean is refused, so no spelling the gateway does not read reaches a provider.
///
/// # Errors
/// [`GatewayError::InvalidRequest`] when `background` is neither a boolean nor `null`.
pub(crate) fn asks_for(request: &Value) -> Result<bool, GatewayError> {
    match request.get("background") {
        None | Some(Value::Null | Value::Bool(false)) => Ok(false),
        Some(Value::Bool(true)) => Ok(true),
        Some(_) => Err(GatewayError::InvalidRequest(
            "`background` must be true or false",
        )),
    }
}

/// The front check of a background create, run after the caller is known: the gateway keeps responses, the create is not
/// `store: false` (a background response is read back, so it is always kept), and this replica has room.
///
/// # Errors
/// [`GatewayError::BackgroundRequiresStore`], [`GatewayError::InvalidRequest`], [`GatewayError::BackgroundCapacity`].
pub(crate) fn admit(gateway: &Gateway, request: &Value) -> Result<Permit, GatewayError> {
    if gateway.responses.is_none() {
        return Err(GatewayError::BackgroundRequiresStore);
    }
    if request.get("store").and_then(Value::as_bool) == Some(false) {
        return Err(GatewayError::InvalidRequest(
            "`store` cannot be false with `background`",
        ));
    }
    gateway
        .background
        .try_acquire()
        .ok_or(GatewayError::BackgroundCapacity)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn now_secs() -> u64 {
    now_ms() / 1000
}

fn status_of(response: &Value) -> &str {
    response.get("status").and_then(Value::as_str).unwrap_or("")
}

/// Whether a status is one a response does not leave.
fn finished(status: &str) -> bool {
    !matches!(status, "queued" | "in_progress")
}

/// The `Response` of a background create at the moment it is accepted: `queued`, with what the request said of itself.
fn queued_object(id: &str, request: &Value, model: &str) -> Value {
    let field = |name: &str, default: Value| {
        request
            .get(name)
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or(default)
    };
    json!({
        "id": id,
        "object": "response",
        "created_at": now_secs(),
        "status": "queued",
        "background": true,
        "error": null,
        "incomplete_details": null,
        "instructions": field("instructions", Value::Null),
        "metadata": field("metadata", json!({})),
        "model": model,
        "output": [],
        "parallel_tool_calls": field("parallel_tool_calls", json!(true)),
        "temperature": field("temperature", Value::Null),
        "tool_choice": field("tool_choice", json!("auto")),
        "tools": field("tools", json!([])),
        "top_p": field("top_p", Value::Null),
        "usage": null,
    })
}

/// `object` with a new status, and the error or the reason that goes with it.
fn ended(mut object: Value, status: &str, code: Option<&str>, message: &str) -> Value {
    object["status"] = json!(status);
    match status {
        "failed" => {
            object["error"] = json!({"code": code.unwrap_or("server_error"), "message": message});
        }
        "cancelled" => object["incomplete_details"] = json!({"reason": "cancelled"}),
        _ => {}
    }
    object
}

/// The terminal event that carries `response` (a `cancelled` one is an `incomplete` event: the stream has no event of its
/// own for it).
fn terminal_event(response: &Value, sequence: usize) -> Value {
    let kind = match status_of(response) {
        "completed" => "response.completed",
        "failed" => "response.failed",
        _ => "response.incomplete",
    };
    json!({"type": kind, "sequence_number": sequence, "response": response})
}

fn is_terminal_type(kind: &str) -> bool {
    matches!(
        kind,
        "response.completed" | "response.failed" | "response.incomplete"
    )
}

/// The type of an event's JSON.
fn type_of(data: &str) -> String {
    serde_json::from_str::<Value>(data)
        .ok()
        .and_then(|event| event.get("type").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default()
}

/// One event as the SSE frame a streamed create writes.
fn frame(data: &str) -> Bytes {
    Bytes::from(format!("event: {}\ndata: {data}\n\n", type_of(data)))
}

/// Accept a background create: store it `queued`, start its task, and answer (ADR-AG-0001, decision 7). `permit` is the
/// task's place on this replica; the task holds it until it ends. A create with `stream: true` is answered with the log
/// followed from its first event.
///
/// # Errors
/// [`GatewayError::ResponseStoreUnavailable`] when the queued response cannot be written: nothing was started.
pub(crate) async fn start(
    gateway: &Arc<Gateway>,
    headers: &HeaderMap,
    mut admitted: Admitted,
    permit: Permit,
    obs: &mut CallObs,
) -> Result<Response, GatewayError> {
    let keep = admitted
        .take_keep()
        .ok_or(GatewayError::BackgroundRequiresStore)?;
    let id = new_response_id();
    let asked_model = admitted
        .request()
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let stream = admitted.request().get("stream").and_then(Value::as_bool) == Some(true);
    let base = queued_object(&id, admitted.request(), &asked_model);
    // The task runs the call itself: the upstream sees a plain streamed create.
    if let Some(request) = admitted.request_mut().as_object_mut() {
        request.remove("background");
        request.remove("previous_response_id");
        request.remove("store");
    }
    let record = StoredResponse {
        response: base.clone(),
        instructions: keep.instructions.clone(),
        model: keep.model.clone(),
        provider: keep.provider.clone(),
        provider_model: Some(keep.provider_model.clone()),
        background: true,
        previous: keep.previous.clone(),
    };
    let unavailable = |keep: &Keep| {
        keep.telemetry.response_store_failure("put");
        GatewayError::ResponseStoreUnavailable
    };
    keep.store
        .put(&keep.account, &id, &record, &keep.input_items)
        .await
        .map_err(|_| unavailable(&keep))?;
    keep.store
        .set_marker(&keep.account, &id, Marker::Heartbeat, now_ms())
        .await
        .map_err(|_| unavailable(&keep))?;

    // The call's own spans and usage event belong to the task; this answer is its own, a 200 with no model call in it.
    std::mem::take(obs).finish(&Outcome {
        status: 200,
        error_type: None,
        meta: ResponseMeta::default(),
    });
    let task = Task {
        gateway: Arc::clone(gateway),
        headers: headers.clone(),
        keep,
        id: id.clone(),
        base: base.clone(),
        _permit: permit,
    };
    let (account, store) = (task.keep.account.clone(), Arc::clone(&task.keep.store));
    let settings = gateway.background.settings();
    let telemetry = gateway.telemetry.clone();
    tokio::spawn(task.run(admitted));
    if stream {
        return Ok(follow(store, telemetry, settings, account, id, 0));
    }
    Ok(Json(base).into_response())
}

struct Task {
    gateway: Arc<Gateway>,
    headers: HeaderMap,
    keep: Keep,
    id: String,
    base: Value,
    _permit: Permit,
}

/// How the task's stream ended.
enum Ending {
    /// The upstream sent its terminal event: the final object.
    Terminal(Value),
    /// A cancel was asked for.
    Cancelled,
    /// The server is stopping ([`Background::stop`]).
    Stopped,
    /// The stream broke or stopped before a terminal event.
    Cut,
}

impl Task {
    async fn run(self, admitted: Admitted) {
        let mut obs = self.gateway.telemetry.begin(&self.headers, Wire::Responses);
        let dispatched = dispatch(
            &self.gateway,
            &self.headers,
            admitted,
            Wire::Responses.operation(),
            true,
            None,
            &mut obs,
        )
        .await;
        match dispatched {
            Err(error) => {
                let status = error.status().as_u16();
                std::mem::take(&mut obs).finish(&Outcome {
                    status,
                    error_type: Some(error.code().to_owned()),
                    meta: ResponseMeta::default(),
                });
                let message = match &error {
                    GatewayError::Upstream(_) => "The model provider could not be reached.",
                    _ => "The call could not be made.",
                };
                self.finish(ended(self.base.clone(), "failed", None, message), 0)
                    .await;
            }
            Ok((Answer::Full { status, body, .. }, _)) => {
                let parsed = serde_json::from_slice::<Value>(&body).ok();
                let object = parsed
                    .as_ref()
                    .filter(|v| status.is_success() && v.get("object") == Some(&json!("response")));
                let finalised = match object {
                    Some(object) => self.adopt(object.clone()),
                    None => {
                        let (code, message) = upstream_error(parsed.as_ref());
                        ended(self.base.clone(), "failed", Some(&code), &message)
                    }
                };
                self.finish(finalised, 0).await;
            }
            Ok((Answer::Stream { chunks, .. }, _)) => {
                // The final object carries the call's `billing_id`, as a create's answer does.
                self.follow_stream(chunks.stamping_raw()).await;
            }
        }
    }

    /// The upstream's final object as this response: the gateway's id, and the marks of a background response.
    fn adopt(&self, mut object: Value) -> Value {
        object["id"] = json!(self.id);
        object["background"] = json!(true);
        if object.get("status").is_none() {
            object["status"] = json!("completed");
        }
        object
    }

    async fn beat(&self) {
        let keep = &self.keep;
        if keep
            .store
            .set_marker(&keep.account, &self.id, Marker::Heartbeat, now_ms())
            .await
            .is_err()
        {
            keep.telemetry.response_store_failure("put");
        }
    }

    async fn cancel_asked(&self) -> bool {
        matches!(
            self.keep
                .store
                .marker(&self.keep.account, &self.id, Marker::Cancel)
                .await,
            Ok(Some(_))
        )
    }

    async fn write(&self, object: Value) -> bool {
        let keep = &self.keep;
        // A response that was deleted while it ran stays deleted.
        match keep.store.get(&keep.account, &self.id).await {
            Ok(Some(_)) => {}
            Ok(None) => return false,
            Err(_) => {
                keep.telemetry.response_store_failure("get");
                return false;
            }
        }
        let record = StoredResponse {
            response: object,
            instructions: keep.instructions.clone(),
            model: keep.model.clone(),
            provider: keep.provider.clone(),
            provider_model: Some(keep.provider_model.clone()),
            background: true,
            previous: keep.previous.clone(),
        };
        if keep
            .store
            .put(&keep.account, &self.id, &record, &keep.input_items)
            .await
            .is_err()
        {
            keep.telemetry.response_store_failure("put");
            return false;
        }
        true
    }

    async fn log(&self, event: &Value) {
        let keep = &self.keep;
        if keep
            .store
            .append_event(&keep.account, &self.id, &event.to_string())
            .await
            .is_err()
        {
            keep.telemetry.response_store_failure("put");
        }
    }

    /// Write the final object, then its terminal event: a follower that sees the event finds the object in its place.
    async fn finish(&self, object: Value, logged: usize) {
        if self.write(object.clone()).await {
            self.log(&terminal_event(&object, logged)).await;
        }
    }

    async fn follow_stream(&self, mut chunks: Box<crate::api::Tapped>) {
        let max_events = self.gateway.background.settings().max_events;
        let tick = (self.gateway.background.settings().stale_after / 3)
            .clamp(Duration::from_millis(10), Duration::from_secs(1));
        let mut ticker = tokio::time::interval(tick);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut sse = SseReader::new();
        let mut logged = 0_usize;
        let mut running = false;
        let mut last_check = Instant::now();
        let mut stopping = self.gateway.background.stopping.subscribe();
        let ending = loop {
            tokio::select! {
                // The guard `wait_for` gives is dropped in the block: it never crosses an await.
                () = async { drop(stopping.wait_for(|stop| *stop).await) } => break Ending::Stopped,
                _ = ticker.tick() => {
                    self.beat().await;
                    if self.cancel_asked().await {
                        break Ending::Cancelled;
                    }
                }
                next = chunks.next() => match next {
                    None => break Ending::Cut,
                    Some(Err(_)) => break Ending::Cut,
                    Some(Ok(chunk)) => {
                        let mut terminal = None;
                        for data in sse.feed(&chunk.raw) {
                            if let Some(done) = self.take(&data, &mut logged, max_events, &mut running).await {
                                terminal = Some(done);
                                break;
                            }
                        }
                        if let Some(object) = terminal {
                            break Ending::Terminal(object);
                        }
                        if last_check.elapsed() >= CHUNK_CHECK {
                            last_check = Instant::now();
                            if self.cancel_asked().await {
                                break Ending::Cancelled;
                            }
                        }
                    }
                },
            }
        };
        // The end of the stream may complete one last event the bytes were holding.
        let ending = match ending {
            Ending::Cut => {
                let mut found = None;
                for data in sse.finish() {
                    if let Some(done) = self
                        .take(&data, &mut logged, max_events, &mut running)
                        .await
                    {
                        found = Some(done);
                        break;
                    }
                }
                found.map_or(Ending::Cut, Ending::Terminal)
            }
            other => other,
        };
        // The upstream stream ends here, whatever the reason: dropping it meters what the provider counted.
        drop(chunks);
        match ending {
            Ending::Terminal(object) => self.finish(object, logged).await,
            Ending::Cancelled => {
                let object = ended(self.base.clone(), "cancelled", None, "");
                self.finish(object, logged).await;
            }
            Ending::Stopped => {
                let object = ended(
                    self.base.clone(),
                    "failed",
                    Some("server_error"),
                    "The server running this background response stopped before it ended.",
                );
                self.finish(object, logged).await;
            }
            Ending::Cut => {
                let object = ended(
                    self.base.clone(),
                    "failed",
                    None,
                    "The model provider's answer was cut off.",
                );
                self.finish(object, logged).await;
            }
        }
    }

    /// One event of the upstream: logged (rewritten to this response's id) while the log has room. A terminal event is not
    /// logged here: [`Task::finish`] writes the object first and the event after. Returns the final object of a terminal
    /// event.
    async fn take(
        &self,
        data: &[u8],
        logged: &mut usize,
        max_events: usize,
        running: &mut bool,
    ) -> Option<Value> {
        let mut event: Value = serde_json::from_slice(data).ok()?;
        let kind = event.get("type").and_then(Value::as_str)?.to_owned();
        if is_terminal_type(&kind) {
            let object = event.get_mut("response").map(Value::take)?;
            return Some(self.adopt(object));
        }
        if let Some(response) = event.get_mut("response").and_then(Value::as_object_mut) {
            response.insert("id".to_owned(), json!(self.id));
        }
        if !*running {
            *running = true;
            let mut object = self.base.clone();
            object["status"] = json!("in_progress");
            self.write(object).await;
        }
        if *logged < max_events
            || (!kind.ends_with(".delta")
                && *logged < max_events.saturating_add(EVENTS_PAST_THE_CAP))
        {
            self.log(&event).await;
            *logged += 1;
        }
        None
    }
}

/// The code and message of an upstream's refusal, from its body when it is in OpenAI's shape.
fn upstream_error(body: Option<&Value>) -> (String, String) {
    let error = body.and_then(|b| b.get("error"));
    let text = |name: &str| error.and_then(|e| e.get(name)).and_then(Value::as_str);
    (
        text("code")
            .filter(|c| !c.is_empty() && c.len() <= 64)
            .unwrap_or("server_error")
            .to_owned(),
        text("message")
            .map(|m| m.chars().take(512).collect::<String>())
            .unwrap_or_else(|| "The model provider refused the call.".to_owned()),
    )
}

// ---- reading ----

/// The state of a stored response as a reader sees it: a background response whose task has not been heard from for
/// `staleAfter` is `failed` with `server_error`, and is written so (ADR-AG-0001, decision 7).
pub(crate) async fn current(
    store: &dyn ResponseStore,
    settings: BackgroundSettings,
    account: &str,
    id: &str,
    stored: StoredResponse,
) -> StoredResponse {
    if !stored.background || finished(status_of(&stored.response)) {
        return stored;
    }
    let beat = match store.marker(account, id, Marker::Heartbeat).await {
        Ok(beat) => beat,
        Err(_) => return stored,
    };
    let stale_ms = u64::try_from(settings.stale_after.as_millis()).unwrap_or(u64::MAX);
    if beat.is_some_and(|ms| now_ms().saturating_sub(ms) <= stale_ms) {
        return stored;
    }
    let object = ended(
        stored.response.clone(),
        "failed",
        Some("server_error"),
        "The server running this background response stopped before it ended.",
    );
    let Ok(Some(items)) = store.input_items(account, id).await else {
        return stored;
    };
    let failed = StoredResponse {
        response: object.clone(),
        ..stored
    };
    if store.put(account, id, &failed, &items).await.is_ok() {
        let count = store
            .events(account, id, 0, settings.max_events.saturating_add(8))
            .await
            .map_or(0, |events| events.len());
        let _ = store
            .append_event(account, id, &terminal_event(&object, count).to_string())
            .await;
    }
    failed
}

/// `GET …/responses/{id}?stream=true&starting_after=N`: the log from the event after `N`, then its end, as SSE.
pub(crate) fn follow(
    store: Arc<dyn ResponseStore>,
    telemetry: crate::telemetry::Telemetry,
    settings: BackgroundSettings,
    account: String,
    id: String,
    from: usize,
) -> Response {
    let body = async_stream::stream! {
        let mut next = from;
        let mut idle = 0_u32;
        loop {
            let events = match store.events(&account, &id, next, 256).await {
                Ok(events) => events,
                Err(_) => {
                    telemetry.response_store_failure("get");
                    return;
                }
            };
            if !events.is_empty() {
                idle = 0;
                for data in events {
                    next += 1;
                    let terminal = is_terminal_type(&type_of(&data));
                    yield Ok::<Bytes, io::Error>(frame(&data));
                    if terminal {
                        return;
                    }
                }
                continue;
            }
            let stored = match store.get(&account, &id).await {
                Ok(Some(stored)) => stored,
                _ => return,
            };
            let stored = current(store.as_ref(), settings, &account, &id, stored).await;
            if finished(status_of(&stored.response)) {
                idle += 1;
                if idle >= FOLLOW_GRACE_POLLS {
                    // The terminal event never came (an expired log, a store that lost it): say how it ended.
                    let event = terminal_event(&stored.response, next);
                    yield Ok(frame(&event.to_string()));
                    return;
                }
            }
            tokio::time::sleep(FOLLOW_POLL).await;
        }
    };
    let mut response = Response::new(Body::from_stream(body));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

/// `POST {openai}/responses/{id}/cancel`: set the flag, wait a moment for the task to write `cancelled`, answer the response.
/// A response that already ended is answered unchanged. Not metered: the task meters the tokens it used.
pub(crate) async fn cancel(
    State(gateway): State<Arc<Gateway>>,
    signed: Option<Extension<SignedCall>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    RawQuery(_): RawQuery,
) -> Response {
    match cancel_inner(&gateway, &headers, signed, &id).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn cancel_inner(
    gateway: &Arc<Gateway>,
    headers: &HeaderMap,
    signed: Option<Extension<SignedCall>>,
    id: &str,
) -> Result<Value, GatewayError> {
    let (caller, store) = reader(gateway, headers, signed).await?;
    let account = caller.scope();
    let account = account.as_str();
    let unavailable = |operation: &'static str| {
        gateway.telemetry.response_store_failure(operation);
        GatewayError::ResponseStoreUnavailable
    };
    if !valid_response_id(id) {
        return Err(GatewayError::ResponseNotFound(id.to_owned()));
    }
    let stored = store
        .get(account, id)
        .await
        .map_err(|_| unavailable("get"))?
        .ok_or_else(|| GatewayError::ResponseNotFound(id.to_owned()))?;
    if !stored.background {
        return Err(GatewayError::NotBackground(id.to_owned()));
    }
    let settings = gateway.background.settings();
    let stored = current(store.as_ref(), settings, account, id, stored).await;
    if finished(status_of(&stored.response)) {
        return Ok(stored.response);
    }
    store
        .set_marker(account, id, Marker::Cancel, now_ms())
        .await
        .map_err(|_| unavailable("put"))?;
    let deadline = Instant::now() + CANCEL_WAIT;
    let mut latest = stored.response;
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
        match store.get(account, id).await {
            Ok(Some(now)) => {
                latest = now.response;
                if finished(status_of(&latest)) {
                    break;
                }
            }
            _ => break,
        }
    }
    Ok(latest)
}

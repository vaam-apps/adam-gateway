//! Shared by the own-key tests: a stub provider, a world of in-memory ports, and the internal API under a fake authenticator.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use adam_gateway::own_keys::checker::Checker;
use adam_gateway::own_keys::directory::MemoryDirectory;
use adam_gateway::own_keys::internal::{Authenticator, Refusal};
use adam_gateway::own_keys::vault::MemoryVault;
use adam_gateway::own_keys::{OwnKeys, OwnProvider};
use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

/// A vault id that is shaped as one.
pub const VID: &str = "0123456789abcdef0123456789abcdef";

/// What the stub answers.
#[derive(Clone, Debug)]
pub struct Script {
    pub status: u16,
    pub body: String,
    pub delay: Duration,
    pub location: Option<String>,
}

impl Script {
    pub fn ok(models: Value) -> Self {
        Self {
            status: 200,
            body: json!({"data": models}).to_string(),
            delay: Duration::ZERO,
            location: None,
        }
    }

    pub fn status(status: u16, body: &str) -> Self {
        Self {
            status,
            body: body.to_owned(),
            delay: Duration::ZERO,
            location: None,
        }
    }
}

/// One request the stub saw.
#[derive(Clone, Debug)]
pub struct Seen {
    pub path: String,
    pub authorization: Option<String>,
    pub api_key: Option<String>,
}

/// A provider on a local port.
pub struct ProviderStub {
    pub base: String,
    pub script: Arc<Mutex<Script>>,
    /// Answers given first, one each, before `script` takes over: the pages of a list.
    pub queue: Arc<Mutex<std::collections::VecDeque<Script>>>,
    pub seen: Arc<Mutex<Vec<Seen>>>,
    pub hits: Arc<AtomicUsize>,
}

#[derive(Clone)]
struct StubState {
    script: Arc<Mutex<Script>>,
    queue: Arc<Mutex<std::collections::VecDeque<Script>>>,
    seen: Arc<Mutex<Vec<Seen>>>,
    hits: Arc<AtomicUsize>,
}

async fn stub_handler(State(state): State<StubState>, request: Request<Body>) -> Response {
    state.hits.fetch_add(1, Ordering::SeqCst);
    let headers = request.headers();
    state.seen.lock().await.push(Seen {
        path: request
            .uri()
            .path_and_query()
            .map(ToString::to_string)
            .unwrap_or_default(),
        authorization: headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
        api_key: headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
    });
    let queued = state.queue.lock().await.pop_front();
    let script = match queued {
        Some(script) => script,
        None => state.script.lock().await.clone(),
    };
    if !script.delay.is_zero() {
        tokio::time::sleep(script.delay).await;
    }
    let mut response = (
        StatusCode::from_u16(script.status).unwrap(),
        script.body.clone(),
    )
        .into_response();
    if let Some(location) = script.location {
        response
            .headers_mut()
            .insert("location", location.parse().unwrap());
    }
    response
}

impl ProviderStub {
    pub async fn start(script: Script) -> Self {
        let state = StubState {
            script: Arc::new(Mutex::new(script)),
            queue: Arc::default(),
            seen: Arc::default(),
            hits: Arc::default(),
        };
        let app = Router::new()
            .fallback(stub_handler)
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            base,
            script: state.script,
            queue: state.queue,
            seen: state.seen,
            hits: state.hits,
        }
    }

    pub async fn say(&self, script: Script) {
        *self.script.lock().await = script;
    }

    pub fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

/// Decides from `x-test-auth`: `orchestrator` (or none) admits, `other` is a workload of another kind, `bad` a bad signature,
/// `down` an identity store that does not answer.
pub struct FakeAuth;

#[async_trait]
impl Authenticator for FakeAuth {
    async fn admit(
        &self,
        parts: &axum::http::request::Parts,
        body: Body,
    ) -> Result<(Bytes, Option<String>), Refusal> {
        match parts
            .headers
            .get("x-test-auth")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("orchestrator")
        {
            "orchestrator" => {}
            "other" => return Err(Refusal::Forbidden),
            "down" => return Err(Refusal::Unavailable),
            "limited" => return Err(Refusal::RateLimited),
            "large" => return Err(Refusal::TooLarge),
            "media" => return Err(Refusal::UnsupportedMediaType),
            _ => return Err(Refusal::Unauthenticated),
        }
        let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap();
        let content_type = parts
            .headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        Ok((bytes, content_type))
    }
}

/// Everything a test needs: the ports in memory, a stub for every provider, the internal router.
pub struct World {
    pub keys: Arc<OwnKeys>,
    pub dir: Arc<MemoryDirectory>,
    pub vault: Arc<MemoryVault>,
    pub stub: ProviderStub,
    pub router: Router,
}

pub async fn world_with(timeout: Duration, ttl: Duration) -> World {
    let stub = ProviderStub::start(Script::ok(json!([]))).await;
    let dir = Arc::new(MemoryDirectory::new());
    let vault = Arc::new(MemoryVault::new());
    let bases: HashMap<OwnProvider, String> = OwnProvider::ALL
        .into_iter()
        .map(|p| (p, stub.base.clone()))
        .collect();
    let keys = Arc::new(OwnKeys::new(
        OwnProvider::ALL,
        dir.clone(),
        vault.clone(),
        Checker::for_stub_servers_only(bases, timeout).unwrap(),
        ttl,
    ));
    let router = adam_gateway::own_keys::internal::router(keys.clone(), Arc::new(FakeAuth));
    World {
        keys,
        dir,
        vault,
        stub,
        router,
    }
}

pub async fn world() -> World {
    world_with(Duration::from_secs(5), Duration::from_secs(60)).await
}

/// CBOR of a JSON value.
pub fn cbor(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    ciborium::into_writer(value, &mut out).unwrap();
    out
}

/// What an internal call answered.
#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    pub headers: HeaderMap,
    pub raw: Vec<u8>,
}

impl Answer {
    pub fn body(&self) -> Option<Value> {
        (!self.raw.is_empty()).then(|| ciborium::from_reader(self.raw.as_slice()).unwrap())
    }
}

pub async fn call(
    router: &Router,
    method: &str,
    path: &str,
    body: Option<&Value>,
    auth: Option<&str>,
) -> Answer {
    use tower::ServiceExt as _;
    let mut request = Request::builder().method(method).uri(path);
    if let Some(auth) = auth {
        request = request.header("x-test-auth", auth);
    }
    let body = match body {
        Some(value) => Body::from(cbor(value)),
        None => Body::empty(),
    };
    let response = router
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let raw = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap()
        .to_vec();
    Answer {
        status,
        headers,
        raw,
    }
}

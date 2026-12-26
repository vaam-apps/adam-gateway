//! The internal API of the own keys (`/internal/own-keys/...`): five routes, one caller, the orchestrator.
//!
//! The routes are the contract's (golden files in `tests/golden/own_keys/`, one per route and answer). They are served on a
//! listener of their own; the edge never reaches it, and a network rule admits the orchestrator's pods alone. On top of the
//! rule, each request must carry the orchestrator's workload signature: any other kind of workload is `403 forbidden`, a bad or
//! missing signature is `401 unauthenticated`. No `x-edge-*` header is read here.
//!
//! Answers are CBOR. A failure is `{class, message}` with a fixed class and a fixed message: never the provider's words, never
//! a vault's, never a key.

use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Extension, Router};
use bytes::Bytes;
use serde_json::{Value, json};

use super::service::{OwnKeyError, OwnKeys};

/// The most a request body may weigh.
const MAX_BODY: usize = 4096;
/// What a caller waits before it repeats a call that got a `503`.
const RETRY_AFTER_SECS: &str = "5";

/// Why a request was not admitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The signature is missing or does not verify.
    Unauthenticated,
    /// A valid signature of a workload that is not the orchestrator.
    Forbidden,
    /// The check could not be made (the identity store did not answer).
    Unavailable,
    /// The caller's key is over its rate limit.
    RateLimited,
    /// The body is over the limit.
    TooLarge,
    /// The media type is not the signed wire's.
    UnsupportedMediaType,
}

/// What the internal API needs to know who calls: the signature's verdict. [`crate::signed_agents::SignedAgents`] is the
/// adapter of a deployment; a test has its own.
#[async_trait]
pub trait Authenticator: Send + Sync {
    /// Admit the request, and give back its body as the signer wrote it (a signed message is opened) with its content type.
    ///
    /// # Errors
    /// [`Refusal`].
    async fn admit(
        &self,
        parts: &axum::http::request::Parts,
        body: Body,
    ) -> Result<(Bytes, Option<String>), Refusal>;
}

#[async_trait]
impl Authenticator for crate::signed_agents::SignedAgents {
    async fn admit(
        &self,
        parts: &axum::http::request::Parts,
        body: Body,
    ) -> Result<(Bytes, Option<String>), Refusal> {
        self.admit_workload(parts, body, ORCHESTRATOR_KIND).await
    }
}

/// The one kind of workload that may call this API.
pub const ORCHESTRATOR_KIND: &str = "orchestrator";

#[derive(Clone)]
struct State_ {
    keys: Arc<OwnKeys>,
    auth: Arc<dyn Authenticator>,
}

#[derive(Clone)]
pub(crate) struct Inner(Option<String>);

/// The router of the internal listener.
pub fn router(keys: Arc<OwnKeys>, auth: Arc<dyn Authenticator>) -> Router {
    let state = State_ { keys, auth };
    Router::new()
        .route(
            "/internal/own-keys/{person}",
            get(status).delete(forget_all),
        )
        .route("/internal/own-keys/{person}/served", get(served))
        .route(
            "/internal/own-keys/{person}/{provider}",
            put(check).delete(forget),
        )
        .route("/internal/own-keys/{person}/{provider}/cap", put(cap))
        .layer(axum::middleware::from_fn_with_state(state.clone(), admit))
        .with_state(state)
}

/// The fixed message of a class.
fn message(class: &str) -> &'static str {
    match class {
        "unauthenticated" => "The request signature is missing or not valid.",
        "forbidden" => "The caller is not allowed on this route.",
        "unknown_provider" => "The provider is not one the gateway serves.",
        "bad_request" => "The request is not what the route reads.",
        "stale_version" => "The version is lower than the one served.",
        "vault_unavailable" => "The key could not be read from the vault.",
        "store_unavailable" => "The gateway's store did not answer.",
        "no_key" => "The gateway holds no key for that provider.",
        "bad_cap" => "The cap is not a whole number from 1 to 2^53-1, or null.",
        "pledge_refused" => "The owner's statement does not hold, or is not the owner's.",
        "stale_revision" => "The ledger holds a newer statement for this project.",
        "ledger_unavailable" => "The ledger did not answer.",
        "auth" => "The provider did not accept the key.",
        "quota" => "The provider says the key has no credit.",
        "unreachable" => "The provider did not answer in time or answered with an error.",
        "rate_limited" => "The caller's key is over its rate limit.",
        "too_large" => "The request body is over the limit.",
        "unsupported_media_type" => "The media type is not the signed wire's.",
        _ => "The request failed.",
    }
}

pub(crate) fn cbor(status: StatusCode, value: &Value) -> Response {
    let mut bytes = Vec::new();
    if ciborium::into_writer(value, &mut bytes).is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/cbor"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub(crate) fn failure(status: StatusCode, class: &str) -> Response {
    let mut response = cbor(status, &json!({"class": class, "message": message(class)}));
    if status == StatusCode::SERVICE_UNAVAILABLE {
        response.headers_mut().insert(
            header::RETRY_AFTER,
            HeaderValue::from_static(RETRY_AFTER_SECS),
        );
    }
    response
}

pub(crate) fn no_content() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

fn refused(error: OwnKeyError) -> Response {
    match error {
        OwnKeyError::UnknownProvider => failure(StatusCode::NOT_FOUND, "unknown_provider"),
        OwnKeyError::BadRequest => failure(StatusCode::BAD_REQUEST, "bad_request"),
        OwnKeyError::StaleVersion => failure(StatusCode::CONFLICT, "stale_version"),
        OwnKeyError::Vault => failure(StatusCode::SERVICE_UNAVAILABLE, "vault_unavailable"),
        OwnKeyError::Provider(f) => failure(StatusCode::UNPROCESSABLE_ENTITY, f.class()),
        // The entry changed while the check ran: nothing was stored, and the caller repeats the check.
        OwnKeyError::Store | OwnKeyError::Changed => {
            failure(StatusCode::SERVICE_UNAVAILABLE, "store_unavailable")
        }
        OwnKeyError::NoKey => failure(StatusCode::NOT_FOUND, "no_key"),
        OwnKeyError::BadCap => failure(StatusCode::BAD_REQUEST, "bad_cap"),
    }
}

/// The middleware: only the orchestrator's signature passes, and the body the handler reads is the signer's.
async fn admit(State(state): State<State_>, request: Request, next: Next) -> Response {
    admit_signed(state.auth.as_ref(), request, next).await
}

/// The step every internal API starts with: `auth` admits the request or it is refused, and the handler finds the signer's body
/// and its content type ([`Inner`]).
pub(crate) async fn admit_signed(
    auth: &dyn Authenticator,
    request: Request,
    next: Next,
) -> Response {
    let (mut parts, body) = request.into_parts();
    match auth.admit(&parts, body).await {
        Ok((bytes, content_type)) => {
            parts.headers.remove(header::CONTENT_LENGTH);
            parts.extensions.insert(Inner(content_type));
            next.run(Request::from_parts(parts, Body::from(bytes)))
                .await
        }
        Err(Refusal::Unauthenticated) => failure(StatusCode::UNAUTHORIZED, "unauthenticated"),
        Err(Refusal::Forbidden) => failure(StatusCode::FORBIDDEN, "forbidden"),
        Err(Refusal::Unavailable) => failure(StatusCode::SERVICE_UNAVAILABLE, "store_unavailable"),
        Err(Refusal::RateLimited) => failure(StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
        Err(Refusal::TooLarge) => failure(StatusCode::PAYLOAD_TOO_LARGE, "too_large"),
        Err(Refusal::UnsupportedMediaType) => {
            failure(StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_media_type")
        }
    }
}

/// A person id is an id's characters, as everywhere in the gateway.
fn person_ok(person: &str) -> bool {
    crate::identity::usable(person)
}

/// The body as a value: CBOR only. Our clients never send JSON on this API, and a signed JSON message is refused like any body that
/// is not what the route reads.
pub(crate) async fn read(content_type: &Inner, body: Body) -> Option<Value> {
    if content_type
        .0
        .as_deref()
        .is_some_and(|c| c.contains("json"))
    {
        return None;
    }
    let bytes = axum::body::to_bytes(body, MAX_BODY).await.ok()?;
    if bytes.is_empty() {
        return None;
    }
    ciborium::from_reader::<Value, _>(bytes.as_ref()).ok()
}

async fn check(
    State(state): State<State_>,
    Path((person, provider)): Path<(String, String)>,
    Extension(kind): Extension<Inner>,
    body: Body,
) -> Response {
    if !person_ok(&person) {
        return refused(OwnKeyError::BadRequest);
    }
    let parsed = read(&kind, body).await;
    // The provider is judged before the body: an unknown provider is 404 whatever the body holds.
    if super::provider::OwnProvider::parse(&provider).is_none() {
        return refused(OwnKeyError::UnknownProvider);
    }
    let Some(object) = parsed.as_ref().and_then(Value::as_object) else {
        return refused(OwnKeyError::BadRequest);
    };
    let (Some(vault_id), Some(version)) = (
        object.get("vaultId").and_then(Value::as_str),
        object.get("version").and_then(Value::as_u64),
    ) else {
        return refused(OwnKeyError::BadRequest);
    };
    // `dailyTokens` is always there: a whole number, or `null` for no cap. The caller is the source of truth for the cap, so a
    // check can never bring a capped key back uncapped.
    let cap = match object.get("dailyTokens") {
        Some(Value::Null) => None,
        Some(Value::Number(n)) => match n.as_u64() {
            Some(n) => Some(n),
            None => return refused(OwnKeyError::BadCap),
        },
        Some(_) => return refused(OwnKeyError::BadCap),
        None => return refused(OwnKeyError::BadRequest),
    };
    match state
        .keys
        .check(&person, &provider, vault_id, version, cap)
        .await
    {
        Ok(models) => {
            let models: Vec<Value> = models
                .iter()
                .map(|m| json!({"name": m.name, "id": m.id, "label": m.label}))
                .collect();
            cbor(StatusCode::OK, &json!({"models": models}))
        }
        Err(error) => {
            tracing::info!(provider = %provider, "an own-key check did not pass");
            refused(error)
        }
    }
}

async fn forget(
    State(state): State<State_>,
    Path((person, provider)): Path<(String, String)>,
) -> Response {
    if !person_ok(&person) {
        return refused(OwnKeyError::BadRequest);
    }
    match state.keys.forget(&person, &provider).await {
        Ok(()) => no_content(),
        Err(error) => refused(error),
    }
}

async fn forget_all(State(state): State<State_>, Path(person): Path<String>) -> Response {
    if !person_ok(&person) {
        return refused(OwnKeyError::BadRequest);
    }
    match state.keys.forget_all(&person).await {
        Ok(()) => no_content(),
        Err(error) => refused(error),
    }
}

async fn cap(
    State(state): State<State_>,
    Path((person, provider)): Path<(String, String)>,
    Extension(kind): Extension<Inner>,
    body: Body,
) -> Response {
    if !person_ok(&person) {
        return refused(OwnKeyError::BadRequest);
    }
    if super::provider::OwnProvider::parse(&provider).is_none() {
        return refused(OwnKeyError::UnknownProvider);
    }
    let parsed = read(&kind, body).await;
    let Some(object) = parsed.as_ref().and_then(Value::as_object) else {
        return refused(OwnKeyError::BadRequest);
    };
    // `dailyTokens` is a whole number or `null`; anything else, and a missing member, is a bad cap.
    let cap = match object.get("dailyTokens") {
        Some(Value::Null) => None,
        Some(Value::Number(n)) => match n.as_u64() {
            Some(n) => Some(n),
            None => return refused(OwnKeyError::BadCap),
        },
        _ => return refused(OwnKeyError::BadCap),
    };
    match state.keys.set_cap(&person, &provider, cap).await {
        Ok(()) => no_content(),
        Err(error) => refused(error),
    }
}

async fn status(State(state): State<State_>, Path(person): Path<String>) -> Response {
    if !person_ok(&person) {
        return refused(OwnKeyError::BadRequest);
    }
    match state.keys.status(&person).await {
        Ok(lines) => {
            let providers: Vec<Value> = lines
                .iter()
                .map(|l| json!({"provider": l.provider, "state": l.state, "lastUsedAt": l.last_used_at}))
                .collect();
            cbor(StatusCode::OK, &json!({"providers": providers}))
        }
        Err(error) => refused(error),
    }
}

#[derive(serde::Deserialize)]
struct ServedQuery {
    month: Option<String>,
}

async fn served(
    State(state): State<State_>,
    Path(person): Path<String>,
    Query(query): Query<ServedQuery>,
) -> Response {
    if !person_ok(&person) {
        return refused(OwnKeyError::BadRequest);
    }
    let Some(month) = query.month else {
        return refused(OwnKeyError::BadRequest);
    };
    match state.keys.served(&person, &month).await {
        Ok(models) => cbor(StatusCode::OK, &json!({"models": models})),
        Err(error) => refused(error),
    }
}

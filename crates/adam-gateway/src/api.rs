//! The HTTP surface: the probes and two front doors, each under its own prefix ([`Surfaces`]): the OpenAI-compatible one
//! (the model list, `POST {openai}/responses` and the legacy `POST {openai}/chat/completions`, default `/openai/v1`) and Anthropic's Messages (`messages.rs`, default
//! `/anthropic/v1`), which shares [`forward`] with the Responses front door. Every call goes: caller (identity
//! port) -> model (catalogue) -> provider (port) -> rate limit -> calls in flight -> balance (budget gate) -> provider call -> answer
//! forwarded **as it arrives**, whatever transport (SSE or WebSocket) the provider spoke (SSE as the provider wrote it, or the compact stream when the caller asks
//! for `application/cbor-seq`) -> usage event after.

use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use adam_service::base_path::BasePath;
use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json};
use bytes::Bytes;
use futures_util::stream::BoxStream;
use futures_util::{Stream, StreamExt as _, TryStreamExt as _};
use serde_json::{Value, json};

use crate::budget::BudgetGate;
use crate::catalogue::{Catalogue, ModelEntry};
use crate::error::GatewayError;
use crate::event::{Chunk, UsageTap};
use crate::identity::{Caller, CallerIdentity};
use crate::provider::{
    ModelProvider, ProviderError, ResponsesEndpoint, UpstreamBody, UpstreamRequest, UpstreamWire,
};
use crate::routing::{RouteKey, Routing};
use crate::signed_agents::SignedCall;
use crate::telemetry::{CallObs, InferenceTarget, Outcome, Telemetry};
use crate::tokens::ResponseMeta;
use crate::usage::{UsageEvent, UsageSink};
use crate::wire::Wire;

/// The largest request body: a long conversation with images is megabytes, not hundreds.
pub const MAX_BODY: usize = 32 << 20;
/// The `Retry-After` of an own call refused by the replica's memory limit, seconds.
const OWN_BUSY_RETRY_SECS: u64 = 5;

/// The request headers worth passing to a provider. Nothing else goes: not `Authorization` (the
/// provider's key replaces it), not an identity header, not a cookie, not `Accept` (the gateway always
/// reads SSE from the provider and makes the caller's form itself).
pub(crate) const FORWARDED: [HeaderName; 1] = [HeaderName::from_static("openai-beta")];

/// Everything a request needs, each part behind its port.
pub struct Gateway {
    /// What models exist, and what they cost.
    pub catalogue: Arc<dyn Catalogue>,
    /// The providers by id.
    pub providers: HashMap<String, Arc<dyn ModelProvider>>,
    /// The speech-to-text providers by id (`wires: [transcriptions]`), which serve the models of kind `transcription`.
    pub transcribers: HashMap<String, Arc<dyn crate::transcribe::Transcriber>>,
    /// The text-to-speech providers by id (`wires: [speech]`), which serve the models of kind `speech`.
    pub synthesizers: HashMap<String, Arc<dyn crate::synthesize::Synthesizer>>,
    /// The limits of the speech doors (`speech`).
    pub speech: crate::transcriptions::SpeechSettings,
    /// The limits of the speech synthesis door (`speech.synthesis`).
    pub synthesis: crate::synthesis::SynthesisSettings,
    /// The live dictation session (`speech.stream`): its limits and the count of each person's open sessions.
    pub stream: crate::speech_stream::Stream,
    /// Who is calling.
    pub identity: Arc<dyn CallerIdentity>,
    /// The signed-agent path (`identity.signedAgents`), when it is on: a cloud agent's signed call, checked here.
    pub signed_agents: Option<Arc<crate::signed_agents::SignedAgents>>,
    /// The rate limit of each model (`limits`), when the file turns it on.
    pub limits: Option<crate::limits::ModelLimits>,
    /// The cap on each person's metered calls in flight (`budget.maxInFlight`, ADR-AG-0004), when it is on.
    pub in_flight: Option<crate::in_flight::InFlight>,
    /// The cap on a provider's calls in flight (`providers[].maxConcurrent`), by provider id. A provider with no entry has no cap.
    pub provider_caps: HashMap<String, crate::in_flight::ProviderCap>,
    /// Where the Responses API's state lives (`responses.store`), when the file names one. Without it, retrieve, delete and
    /// input items answer 501 and a create keeps nothing (ADR-AG-0001).
    pub responses: Option<Arc<dyn crate::store::ResponseStore>>,
    /// The background responses this replica runs (`responses.background`, ADR-AG-0001).
    pub background: crate::background::Background,
    /// The balance check.
    pub budget: BudgetGate,
    /// Where usage events go.
    pub usage: Arc<dyn UsageSink>,
    /// Spans, metrics and logs (GenAI semantic conventions).
    pub telemetry: Telemetry,
    /// The limits of the Responses WebSocket mode (`responses.websocket`, ADR-AG-0002).
    pub websocket: crate::responses_ws::WebsocketSettings,
    /// What a person's files and images become toward each provider (`providers[].files`, ADR-AG-0009). `None` when no provider
    /// sets `files`: no call is touched.
    pub files: Option<Arc<crate::input_files::Files>>,
    /// A person's own model keys (`ownKeys`), when the deployment turns them on. Off by default.
    pub own_keys: Option<Arc<crate::own_keys::OwnKeys>>,
    /// The calls on a person's own models: the cap, the key, the adapter that carries it, the count. Set with `own_keys`.
    pub own_calls: Option<Arc<crate::own_keys::call::OwnCalls>>,
}

/// Where each provider-compatible surface is served, under the service's base path. Every surface
/// has a prefix of its own, never the bare root (the owner's decision of 2026-12-03), so a second
/// surface (Anthropic's Messages, say) can sit beside the first on the same host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Surfaces {
    /// The OpenAI-compatible surface: `{openai}/models`, `{openai}/models/{id}` and
    /// `{openai}/responses` (default [`DEFAULT_OPENAI`]).
    pub openai: BasePath,
    /// Anthropic's Messages surface: `{anthropic}/messages`, `{anthropic}/models` and
    /// `{anthropic}/models/{id}` (default [`DEFAULT_ANTHROPIC`]).
    pub anthropic: BasePath,
    /// The speech surface: `{speech}/stream`, the live dictation session (default [`DEFAULT_SPEECH`]).
    pub speech: BasePath,
}

/// The OpenAI-compatible surface's default prefix: `/v1` of OpenAI's own API, under `/openai`.
pub const DEFAULT_OPENAI: &str = "/openai/v1";

/// Anthropic's Messages surface's default prefix: `/v1` of Anthropic's own API, under `/anthropic`.
pub const DEFAULT_ANTHROPIC: &str = "/anthropic/v1";

/// The speech surface's default prefix: `/speech/v1`, beside `/openai/v1` and `/anthropic/v1`.
pub const DEFAULT_SPEECH: &str = "/speech/v1";

impl Default for Surfaces {
    fn default() -> Self {
        Self {
            openai: BasePath::parse(DEFAULT_OPENAI).unwrap_or_default(),
            anthropic: BasePath::parse(DEFAULT_ANTHROPIC).unwrap_or_default(),
            speech: BasePath::parse(DEFAULT_SPEECH).unwrap_or_default(),
        }
    }
}

/// The router, every surface at its default prefix. Probes and the model list need no identity; the
/// calls do.
pub fn router(gateway: Arc<Gateway>) -> Router {
    router_under(&BasePath::root(), &Surfaces::default(), gateway)
}

/// [`router`] with each surface under `base` (`listen.basePath`) and its own prefix
/// (`surfaces.*.basePath`): `{base}{openai}/responses`, `{base}{anthropic}/messages`, and nothing at any
/// other path. The probes
/// stay at the root.
pub fn router_under(base: &BasePath, surfaces: &Surfaces, gateway: Arc<Gateway>) -> Router {
    let probes = Router::new()
        .route("/healthz", get(|| async { StatusCode::OK }))
        .route("/readyz", get(ready))
        .with_state(gateway.clone());
    let under =
        |surface: &BasePath| BasePath::parse(&base.join(surface.as_str())).unwrap_or_default();
    let signed = gateway.signed_agents.clone();
    let calls = under(&surfaces.openai)
        .nest(openai_surface(gateway.clone()))
        .merge(
            under(&surfaces.anthropic).nest(
                crate::messages::router()
                    .layer(DefaultBodyLimit::max(MAX_BODY))
                    .with_state(gateway.clone()),
            ),
        )
        // The live dictation session: a WebSocket upgrade, read like the Responses mode's (the stamp before any frame).
        .merge(under(&surfaces.speech).nest(speech_surface(gateway)));
    // Under the signed path, which takes the header off every call it reads: one still here is no signed call.
    let calls = calls.layer(axum::middleware::from_fn(
        crate::project::refuse_outside_the_signed_path,
    ));
    // The signed-agent path sees the path as the signer signed it: outside the nests, before any prefix is taken off.
    let calls = match signed {
        Some(signed) => calls.layer(axum::middleware::from_fn_with_state(
            signed,
            crate::signed_agents::admit,
        )),
        None => calls,
    };
    // The legacy Chat Completions route marks every answer, whoever refused the call (the owner, 2026-12-04). It is the
    // outermost layer, so a refusal of the signed-agent path or of the body limit carries the headers too.
    let openai = under(&surfaces.openai);
    let legacy = Arc::new(crate::completions::Legacy::new(
        format!("{}/chat/completions", openai.as_str().trim_end_matches('/')),
        &format!("{}/responses", openai.as_str().trim_end_matches('/')),
    ));
    let calls = calls.layer(axum::middleware::from_fn_with_state(
        legacy,
        crate::completions::mark_legacy,
    ));
    calls.merge(probes)
}

/// The OpenAI-compatible surface: the model list and the Responses API.
fn openai_surface(gateway: Arc<Gateway>) -> Router {
    Router::new()
        .route("/models", get(list_models))
        .route("/models/{id}", get(get_model))
        .route("/responses", post(call).get(crate::responses_ws::upgrade))
        .route(
            "/responses/input_tokens",
            post(crate::input_tokens::count_input_tokens),
        )
        .route("/responses/compact", post(compact))
        // Speech to text (the speech slice): OpenAI's file API. Its own body limit, from `speech.transcription.maxBodyBytes`,
        // applies to this route alone: the layer on the route is inside the router's.
        .route(
            "/audio/transcriptions",
            post(crate::transcriptions::transcribe)
                .layer(DefaultBodyLimit::max(gateway.speech.max_body_bytes)),
        )
        // Text to speech: OpenAI's speech API. Its body limit follows `speech.synthesis.maxInputChars`.
        .route(
            "/audio/speech",
            post(crate::synthesis::speak)
                .layer(DefaultBodyLimit::max(gateway.synthesis.max_body_bytes())),
        )
        // Legacy (the owner's decision of 2026-12-04): for clients that still speak Chat Completions.
        .route(
            "/chat/completions",
            post(crate::completions::chat_completions),
        )
        .route(
            "/responses/{response_id}",
            get(crate::responses::retrieve).delete(crate::responses::delete),
        )
        .route(
            "/responses/{response_id}/cancel",
            post(crate::background::cancel),
        )
        .route(
            "/responses/{response_id}/input_items",
            get(crate::responses::input_items),
        )
        // ADR-AG-0007: the context breakdown of a stored conversation.
        .route(
            "/responses/{response_id}/context",
            get(crate::context::context),
        )
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(gateway)
}

/// The speech surface: the live dictation session.
fn speech_surface(gateway: Arc<Gateway>) -> Router {
    Router::new()
        .route("/stream", get(crate::speech_stream::upgrade))
        .with_state(gateway)
}

/// Ready when the catalogue has a model and every model's provider exists. A provider that is down is
/// not a reason to leave rotation: the other models still serve (a call to it says 502 by itself).
async fn ready(State(gateway): State<Arc<Gateway>>) -> StatusCode {
    let models = gateway.catalogue.all_models().await;
    if !models.is_empty()
        && models.iter().all(|model| {
            gateway.providers.contains_key(&model.provider)
                || gateway.transcribers.contains_key(&model.provider)
                || gateway.synthesizers.contains_key(&model.provider)
        })
    {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

/// The caller of a model list, when there is one: the public list is open to everybody. A person's own models are listed only to
/// a call that the signed path decided: the person is the `sub` of the prompt record the gateway verified itself. A request on the
/// edge path, with whatever stamp, is the public list: a public route trusts no identity header with a person's keys.
pub(crate) fn list_caller(signed: Option<SignedCall>) -> Option<Caller> {
    signed.and_then(|SignedCall(outcome)| outcome.ok())
}

/// A call or a read of a model named `own.…` while the store of the person's keys does not answer is never answered as "no such
/// model": it is `503 own_key_unavailable`. Only a caller who may have own models (the person, spending their own account) is
/// asked, so the answer says nothing about anybody else.
pub(crate) async fn own_gate(
    gateway: &Gateway,
    caller: Option<&Caller>,
    name: &str,
) -> Result<(), GatewayError> {
    if !name.starts_with("own.") {
        return Ok(());
    }
    let (Some(keys), Some(caller)) = (&gateway.own_keys, caller) else {
        return Ok(());
    };
    let Some(person) = caller.own_person() else {
        return Ok(());
    };
    keys.resolve(person, name)
        .await
        .map(|_| ())
        .map_err(|_| GatewayError::OwnKeyUnavailable)
}

async fn list_models(
    State(gateway): State<Arc<Gateway>>,
    signed: Option<Extension<SignedCall>>,
) -> Json<Value> {
    let caller = list_caller(signed.map(|Extension(call)| call));
    let data: Vec<Value> = gateway
        .catalogue
        .models(caller.as_ref())
        .await
        .iter()
        .map(|model| model.to_json())
        .collect();
    Json(json!({"object": "list", "data": data}))
}

async fn get_model(
    State(gateway): State<Arc<Gateway>>,
    Path(id): Path<String>,
    signed: Option<Extension<SignedCall>>,
) -> Response {
    let caller = list_caller(signed.map(|Extension(call)| call));
    if let Err(error) = own_gate(&gateway, caller.as_ref(), &id).await {
        return error.into_response();
    }
    match gateway.catalogue.model(caller.as_ref(), &id).await {
        Some(model) => Json(model.to_json()).into_response(),
        None => GatewayError::ModelNotFound(id).into_response(),
    }
}

async fn call(
    State(gateway): State<Arc<Gateway>>,
    signed: Option<Extension<SignedCall>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut obs = gateway.telemetry.begin(&headers, Wire::Responses);
    let signed = signed.map(|Extension(call)| call);
    match proxy(&gateway, &headers, signed, body, &mut obs).await {
        Ok(mut response) => {
            // The answer's form depends on `Accept`, so a cache must key on it.
            response
                .headers_mut()
                .append(header::VARY, HeaderValue::from_static("Accept"));
            response
        }
        Err(error) => {
            // A refusal before or without an answer: the spans end here, with the status the caller sees.
            std::mem::take(&mut obs).finish(&Outcome {
                status: error.status().as_u16(),
                error_type: Some(error.code().to_owned()),
                meta: ResponseMeta::default(),
            });
            let mut response = error.into_response();
            response
                .headers_mut()
                .append(header::VARY, HeaderValue::from_static("Accept"));
            response
        }
    }
}

/// Whether `Accept` lists a media range that matches one of `names` (compared whole, ignoring case) and is
/// not refused with `q=0`.
pub(crate) fn accepts(headers: &HeaderMap, names: &[&str]) -> bool {
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|range| {
            let mut parts = range.split(';');
            let media = parts.next().unwrap_or("").trim();
            let refused = parts.any(|p| {
                p.trim()
                    .strip_prefix("q=")
                    .and_then(|q| q.trim().parse::<f32>().ok())
                    .is_some_and(|q| q <= 0.0)
            });
            !refused && names.iter().any(|name| media.eq_ignore_ascii_case(name))
        })
}

/// Whether the caller asked for the compact stream: `application/cbor-seq` in `Accept`, not refused with
/// `q=0`. Any other `Accept`, or none, gets SSE (ADR-0058).
fn wants_compact(headers: &HeaderMap) -> bool {
    accepts(headers, &[adam_llm_stream::MEDIA_TYPE])
}

/// What the provider answered, after the steps every front door shares.
pub(crate) enum Answer {
    /// A whole body: a provider's error, or a JSON answer. Already recorded.
    Full {
        /// The provider's status.
        status: StatusCode,
        /// The provider's `content-type`.
        content_type: Option<String>,
        /// The body, as the provider's adapter rendered it (Responses JSON, or OpenAI's error shape), with the call's
        /// `billing_id` in its `usage` when it has one.
        body: Bytes,
        /// The id the call is debited under, when it is metered and debited ([`crate::billing_id`]).
        billing_id: Option<String>,
    },
    /// A streamed answer, recorded when it ends or is dropped.
    Stream {
        /// The provider's status.
        status: StatusCode,
        /// The provider's `content-type`.
        content_type: Option<String>,
        /// The chunks, tapped for usage.
        chunks: Box<Tapped>,
    },
}

/// Who is calling: a signed agent's call was decided by the signed-agent path; any other is the edge's, read from its
/// headers. The account is the one that pays on the signed-agent path.
pub(crate) async fn caller_of(
    gateway: &Gateway,
    headers: &HeaderMap,
    signed: Option<SignedCall>,
) -> Result<Caller, GatewayError> {
    match signed {
        Some(SignedCall(outcome)) => outcome.map_err(GatewayError::Signed),
        None => gateway
            .identity
            .caller(headers)
            .await
            .map_err(|_| GatewayError::MissingIdentity),
    }
}

/// How a call meets the response store (ADR-AG-0001) when one is configured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stateful {
    /// Not at all: the call neither continues from a stored response nor leaves one.
    No,
    /// `previous_response_id` is resolved (a Responses provider that kept the response gets the id as it is) and the
    /// answer is stored when the create's `store` is not `false`.
    Yes,
    /// As [`Stateful::Yes`], but the history always goes into `input` and the id is dropped, so the caller holds the
    /// whole conversation of the call (the WebSocket mode remembers it for a `store: false` response).
    EmulateOnly,
}

/// What a front door's `build` makes of the caller's body: the gateway's Responses request, and the caller's
/// `prompt_cache_key` when the request does not carry it (Chat Completions leaves it out of the request it makes). The
/// key only routes the call (ADR-AG-0006).
pub(crate) struct Built {
    /// The Responses request, its `model` still the caller's.
    pub(crate) request: Value,
    /// The caller's `prompt_cache_key`, when the front door read one that `request` does not carry.
    pub(crate) cache_key: Option<String>,
}

impl From<Value> for Built {
    fn from(request: Value) -> Self {
        Self {
            request,
            cache_key: None,
        }
    }
}

/// A call that passed the front steps (caller, model, effort, provider, limits, calls in flight, balance) and is not yet
/// sent.
pub(crate) struct Admitted {
    caller: Caller,
    /// The Responses request, its `model` still the caller's.
    request: Value,
    entry: Arc<ModelEntry>,
    provider: Arc<dyn ModelProvider>,
    /// What the response store keeps of the answer, when the create is stored (ADR-AG-0001).
    keep: Option<crate::responses::Keep>,
    /// The call's slot of the in-flight cap (ADR-AG-0004): it goes to the call's [`Recorder`], and dropping the call
    /// anywhere before gives it back.
    slot: crate::in_flight::Slots,
    /// What a call on a person's own model does when it ends.
    own: Option<crate::own_keys::call::OwnCall>,
}

/// The steps every front door shares (ADR-0058): caller, model, effort, provider, balance, the provider call, and
/// the recorder that writes the usage event. `build` turns the caller's body into a Responses request, the
/// gateway's one internal request; it runs after the caller is known, so a call without identity is a 401
/// whatever its body. `stream` forces the call upstream streamed. `operation` is the usage event's.
pub(crate) async fn forward(
    gateway: &Arc<Gateway>,
    headers: &HeaderMap,
    signed: Option<SignedCall>,
    operation: &'static str,
    stream: bool,
    obs: &mut CallObs,
    build: impl FnOnce() -> Result<Built, GatewayError>,
) -> Result<(Answer, Arc<ModelEntry>), GatewayError> {
    let admitted = admit(gateway, headers, signed, Stateful::No, build).await?;
    dispatch(gateway, headers, admitted, operation, stream, None, obs).await
}

/// The front steps of [`forward`]: everything up to the provider call, so a caller may still choose what to send.
/// For the Responses front door (`stateful`) they include the response store (ADR-AG-0001): `previous_response_id` is
/// resolved against the account's stored responses before the limits and the balance are asked, and the answer is
/// written to the store after it ends, when the create's `store` is not `false`.
///
/// A model that several providers serve picks its upstream here, once per call, by the call's routing key
/// (ADR-AG-0006): the upstream of the stored response it continues, its `prompt_cache_key`, its conversation's first
/// items, or its account. The key is made and dropped here; only the rule that picked is counted.
pub(crate) async fn admit(
    gateway: &Arc<Gateway>,
    headers: &HeaderMap,
    signed: Option<SignedCall>,
    stateful: Stateful,
    build: impl FnOnce() -> Result<Built, GatewayError>,
) -> Result<Admitted, GatewayError> {
    let wire = Wire::Responses;
    // A person's own model is called on the signed path only: the identity headers of a public route never unlock a key.
    let on_signed_path = signed.is_some();
    let caller = caller_of(gateway, headers, signed).await?;

    let Built {
        mut request,
        cache_key,
    } = build()?;
    let object = request.as_object().ok_or(GatewayError::InvalidRequest(
        "the body is not a JSON object",
    ))?;
    let asked = object
        .get("model")
        .and_then(Value::as_str)
        .ok_or(GatewayError::InvalidRequest("`model` is missing"))?
        .to_owned();
    // `previous_response_id` means something only with a store, on the doors that keep state (ADR-AG-0001).
    let previous_id = gateway
        .responses
        .as_ref()
        .filter(|_| stateful != Stateful::No)
        .and_then(|_| object.get("previous_response_id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    // The stored response the create continues, when it was read to route the call.
    let mut previous = None;
    // The rate limit and the calls in flight come before any work of the directory or the vault, and for every name that
    // looks like a person's own, so what they count says nothing about whose key it is. They count under one word, not under
    // the name a caller wrote, and with the person's own limit alone: a name anybody can make up never uses up a limit that
    // all callers share.
    let mut slot = crate::in_flight::Slots::default();
    let own_name = asked.starts_with("own.");
    if own_name && on_signed_path && gateway.own_calls.is_some() {
        if let Some(limits) = &gateway.limits {
            limits.admit_account_only(&caller, "own").await?;
        }
        if let Some(cap) = &gateway.in_flight {
            slot.extend(cap.admit(&caller).await?);
        }
    }
    // A name that starts with `own.` is the directory's alone, read once: on the signed path, for the person who spends their own
    // account. Anything else is an unknown name. A store that does not answer is never "no such model": it is a 503.
    let mut own_resolved = None;
    let entry = if own_name {
        let (Some(calls), true, Some(person)) = (
            gateway.own_calls.as_ref(),
            on_signed_path,
            caller.own_person(),
        ) else {
            return Err(GatewayError::ModelNotFound(asked));
        };
        match calls.keys().resolve(person, &asked).await {
            Err(_) => return Err(GatewayError::OwnKeyUnavailable),
            Ok(None) => return Err(GatewayError::ModelNotFound(asked)),
            Ok(Some(resolved)) => {
                let entry = Arc::new(crate::own_keys::catalogue::entry_of(&resolved));
                own_resolved = Some(resolved);
                entry
            }
        }
    } else {
        match gateway.catalogue.shared(Some(&caller), &asked).await {
            None => gateway
                .catalogue
                .model(Some(&caller), &asked)
                .await
                .ok_or(GatewayError::ModelNotFound(asked))?,
            Some(shared) => {
                if let (Some(store), Some(id)) = (&gateway.responses, &previous_id) {
                    previous = Some(
                        crate::responses::previous_of(
                            store.as_ref(),
                            &gateway.telemetry,
                            &caller,
                            id,
                        )
                        .await?,
                    );
                }
                let chain = previous
                    .as_ref()
                    .and_then(|stored: &crate::store::StoredResponse| {
                        Some((stored.provider.as_str(), stored.provider_model.as_deref()?))
                    });
                let cache_key = cache_key
                    .as_deref()
                    .or_else(|| request.get("prompt_cache_key").and_then(Value::as_str));
                let key = RouteKey::of(&caller.scope(), &asked, &request, cache_key);
                let (entry, reason) = shared.pick(&Routing { chain, key });
                gateway
                    .telemetry
                    .upstream_pick(&entry.id, &entry.provider, reason);
                entry
            }
        }
    };
    // A speech model is served by the speech door only.
    if entry.extras.kind != crate::catalogue::ModelKind::Text {
        return Err(GatewayError::UnsupportedWire);
    }
    let object = request.as_object().ok_or(GatewayError::InvalidRequest(
        "the body is not a JSON object",
    ))?;

    // The effort is the Responses API's `reasoning.effort`. Only a catalogue entry that lists efforts
    // refuses anything (ADR-0058, amended 2026-11-30).
    let effort = object
        .get("reasoning")
        .and_then(|r| r.get("effort"))
        .and_then(Value::as_str);
    if let Some(effort) = effort
        && !entry.accepts_effort(effort)
    {
        return Err(GatewayError::UnsupportedReasoningEffort {
            model: entry.id.clone(),
            effort: effort.to_owned(),
            supported: entry
                .extras
                .reasoning
                .as_ref()
                .map(|r| r.supported_efforts.clone())
                .unwrap_or_default(),
        });
    }

    // A person's own model: the cap, the key and an adapter for this call, built from the person's entry. No provider of the
    // file is looked up, so no error of this branch can end at a platform key or a platform model.
    let mut own = None;
    let provider = if let Some(resolved) = &own_resolved {
        let (Some(calls), Some(person)) = (gateway.own_calls.as_ref(), caller.own_person()) else {
            return Err(GatewayError::ModelNotFound(entry.id.clone()));
        };
        let admission = calls.admit(person, resolved).await?;
        own = Some(admission.call);
        admission.provider
    } else {
        gateway
            .providers
            .get(&entry.provider)
            .filter(|provider| provider.speaks(wire))
            .cloned()
            .ok_or(GatewayError::UnsupportedWire)?
    };

    // A model whose entry carries a table of budgets (draft ADR `docs/adr/proposed-effort-budgets.md`) takes a token budget
    // where others take a level: the caller keeps sending `reasoning.effort`, and the gateway adds the budget the table
    // gives it. Only a Responses upstream passes the member on, so no other wire gets it (the load refuses the pairing).
    if entry.has_budgets() && provider.upstream_wire() == UpstreamWire::Responses {
        apply_budget(&entry, &mut request)?;
    }

    // A `compaction` item left in the input is not the gateway's (the front door expanded its own): only a
    // Responses upstream can read it (ADR-AG-0001, decision 9).
    if provider.upstream_wire() != UpstreamWire::Responses
        && crate::compaction::has_foreign(&request)
    {
        return Err(GatewayError::CompactionItemUnsupported);
    }

    // The response store (ADR-AG-0001): what the create continues from, and what it will leave behind. The history is read
    // before the limits and the balance, so a call to an unknown response costs neither.
    let mut keep = None;
    if stateful != Stateful::No
        && let Some(store) = &gateway.responses
    {
        let object = request.as_object_mut().ok_or(GatewayError::InvalidRequest(
            "the body is not a JSON object",
        ))?;
        let kept_input = crate::responses::input_items_of(object);
        let instructions = object
            .get("instructions")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(previous_id) = &previous_id {
            let previous = match previous.take() {
                Some(stored) => stored,
                None => {
                    crate::responses::previous_of(
                        store.as_ref(),
                        &gateway.telemetry,
                        &caller,
                        previous_id,
                    )
                    .await?
                }
            };
            crate::responses::continue_from(
                store.as_ref(),
                &gateway.telemetry,
                &caller,
                object,
                previous_id,
                previous,
                |stored| {
                    stateful == Stateful::Yes
                        && provider.keeps_responses()
                        // A background response has the gateway's own id: the upstream never saw it.
                        && !stored.background
                        && stored.provider == entry.provider
                },
            )
            .await?;
            if provider.upstream_wire() != UpstreamWire::DeepInfra {
                crate::responses::drop_reasoning(object);
            }
        }
        if object.get("store").and_then(Value::as_bool) != Some(false) {
            keep = Some(crate::responses::Keep {
                store: Arc::clone(store),
                telemetry: gateway.telemetry.clone(),
                account: caller.scope(),
                input_items: kept_input,
                instructions,
                model: entry.id.clone(),
                provider: entry.provider.clone(),
                provider_model: entry.provider_model.clone(),
                previous: previous_id,
            });
        }
    }

    // Before the balance and the provider: a limited call costs neither. An own model was limited before its directory was read.
    if own_resolved.is_none() {
        if let Some(limits) = &gateway.limits {
            limits.admit(&caller, &entry.id).await?;
        }
        // ADR-AG-0004: after the rate limit and before the balance, so a call over the cap costs neither. A refusal of the
        // balance drops the slot, which gives it back.
        if let Some(cap) = &gateway.in_flight {
            slot.extend(cap.admit(&caller).await?);
        }
    }
    // The provider's own cap: its slots are full, so the model is busy. A 429 `model_busy` before the balance and the
    // provider, so it costs neither; the person's slot just taken goes back with the refusal.
    if let Some(cap) = gateway.provider_caps.get(&entry.provider) {
        slot.push(cap.admit(&entry.id).await?);
    }
    // The platform charges nothing for a person's own model, so the balance is not asked: a person with no credit still has
    // their own key.
    if entry.billing == crate::catalogue::Billing::Priced {
        gateway.budget.admit(&caller).await?;
    }

    Ok(Admitted {
        caller,
        request,
        entry,
        provider,
        keep,
        slot,
        own,
    })
}

/// The members llama.cpp reads as a thinking budget. A caller never sets them for a model with a table: the gateway's value
/// is the only one, and a second silent winner would hide which one applied.
const BUDGET_MEMBERS: [&str; 2] = ["thinking_budget_tokens", "reasoning_budget_tokens"];

/// Sets `thinking_budget_tokens` from the model's table for the request's `reasoning.effort`, and takes the named level out
/// of the body (the whole `reasoning` object when nothing else is left in it): llama.cpp turns a level into a template
/// variable and throws when the model's chat template rejects the word, so a model that takes a budget never gets one.
/// A level the table gives no number (`null`: no limit) loses its `effort` too and gets no budget: thinking stays on and
/// unrestricted. No effort or `none` (thinking off, no budget) add nothing and `none` stays in the body. The budget is capped at
/// the caller's `max_output_tokens`: thinking counts toward the output limit, and a lower limit is a ceiling the caller
/// chose, so the call still works instead of being refused for a number the caller never wrote.
fn apply_budget(entry: &ModelEntry, request: &mut Value) -> Result<(), GatewayError> {
    let object = request.as_object_mut().ok_or(GatewayError::InvalidRequest(
        "the body is not a JSON object",
    ))?;
    if let Some(member) = BUDGET_MEMBERS.iter().find(|m| object.contains_key(**m)) {
        return Err(GatewayError::ChatRefused {
            code: "unknown_parameter",
            param: (*member).to_owned(),
            why: "the gateway sets the thinking budget of this model from reasoning.effort",
        });
    }
    let budget = object
        .get("reasoning")
        .and_then(|r| r.get("effort"))
        .and_then(Value::as_str)
        .and_then(|effort| entry.reasoning_budget(effort));
    if let Some(tokens) = budget {
        if let Some(reasoning) = object.get_mut("reasoning").and_then(Value::as_object_mut) {
            reasoning.remove("effort");
            if reasoning.is_empty() {
                object.remove("reasoning");
            }
        }
        if let Some(mut tokens) = tokens {
            if let Some(limit) = object.get("max_output_tokens").and_then(Value::as_u64) {
                tokens = tokens.min(limit.max(1));
            }
            object.insert("thinking_budget_tokens".to_owned(), Value::from(tokens));
        }
    }
    Ok(())
}

impl Admitted {
    /// The Responses request as it stands after the front steps (its `model` still the caller's).
    pub(crate) fn request(&self) -> &Value {
        &self.request
    }

    /// The same, to change before the provider call.
    pub(crate) fn request_mut(&mut self) -> &mut Value {
        &mut self.request
    }

    /// Whether the call is on a person's own model.
    pub(crate) fn is_own(&self) -> bool {
        self.own.is_some()
    }

    /// What the response store keeps of the answer; the caller of this takes over writing it.
    pub(crate) fn take_keep(&mut self) -> Option<crate::responses::Keep> {
        self.keep.take()
    }
}

/// The provider call and the recorder of [`forward`], for a request that was admitted. `endpoint` is `None` for a
/// create, or the optional endpoint the call is for.
pub(crate) async fn dispatch(
    gateway: &Arc<Gateway>,
    headers: &HeaderMap,
    admitted: Admitted,
    operation: &'static str,
    stream: bool,
    endpoint: Option<ResponsesEndpoint>,
    obs: &mut CallObs,
) -> Result<(Answer, Arc<ModelEntry>), GatewayError> {
    let wire = Wire::Responses;
    let Admitted {
        caller,
        mut request,
        entry,
        provider,
        keep,
        slot,
        mut own,
    } = admitted;
    let object = request.as_object_mut().ok_or(GatewayError::InvalidRequest(
        "the body is not a JSON object",
    ))?;
    // The files of the call, resolved toward this provider (ADR-AG-0009): after the response store kept the ids, before the body
    // is rendered. The share of the replica's budget they take is held until the request has been sent.
    let files_held = match &gateway.files {
        Some(files) => files
            .resolve(&entry.provider, &caller, object)
            .await
            .map_err(GatewayError::File)?,
        None => crate::input_files::Held::default(),
    };
    // The provider knows the model by its own name.
    object.insert(
        "model".to_owned(),
        Value::String(entry.provider_model.clone()),
    );
    // A person's own model is always asked to stream: an answer that is built whole at the end would go on at the provider after the
    // caller has left, and nothing of it would be seen. A caller who wants the whole answer gets it assembled here from the stream.
    let caller_streams = stream || object.get("stream").and_then(Value::as_bool) == Some(true);
    let assemble = own.is_some() && !caller_streams;
    if stream || own.is_some() {
        object.insert("stream".to_owned(), Value::Bool(true));
    }
    // A person's own model: the input is estimated from what is sent (the history of `previous_response_id` and the files are in
    // by now) and booked on the day's counter in one step with the cap, before the provider is asked. A call that ends in any way
    // from here on keeps at least that booking.
    if let Some(call) = own.as_mut() {
        call.book(crate::own_keys::call::estimate_tokens(&request))
            .await?;
    }
    let upstream_body = serde_json::to_vec(&request)
        .map_err(|_| GatewayError::InvalidRequest("the body could not be re-encoded"))?;
    // The calls on own models hold their request and, unstreamed, their answer: this replica holds only so much of it at once. A call
    // that does not fit is refused before the provider is asked, its booking given back.
    if let Some(call) = own.as_mut()
        && !call.hold_memory(upstream_body.len(), assemble)
    {
        call.give_back().await;
        return Err(GatewayError::ModelBusy {
            model: entry.id.clone(),
            retry_after: OWN_BUSY_RETRY_SECS,
        });
    }
    let mut forwarded: Vec<_> = FORWARDED
        .iter()
        .filter_map(|name| headers.get(name).map(|value| (name.clone(), value.clone())))
        .collect();
    // The provider's own spans become children of this call's span. A person's own model is named `own` there, as in every metric:
    // never its name, its provider or its host.
    if own.is_some() {
        let neutral = ModelEntry {
            id: "own".to_owned(),
            name: "own".to_owned(),
            provider: "own".to_owned(),
            provider_model: "own".to_owned(),
            ..(*entry).clone()
        };
        let target = crate::provider::ProviderTarget {
            name: "own".to_owned(),
            address: "own".to_owned(),
            port: 0,
            transport: provider.target().transport,
        };
        // The provider is a third party: it gets the call and the key, and no header of the caller and no trace id.
        let _ = obs.inference(
            &InferenceTarget {
                provider: &target,
                entry: &neutral,
            },
            &request,
        );
        forwarded.clear();
    } else {
        forwarded.extend(obs.inference(
            &InferenceTarget {
                provider: provider.target(),
                entry: &entry,
            },
            &request,
        ));
    }

    let sent = provider
        .send(
            wire,
            UpstreamRequest {
                body: Bytes::from(upstream_body),
                headers: forwarded,
                endpoint,
            },
        )
        .await;
    drop(files_held);
    let upstream = match (sent, own.as_ref()) {
        (Ok(upstream), _) => upstream,
        (Err(error), None) => return Err(error.into()),
        // The provider's words never leave: one class of the contract, or the adapter's own fixed refusal. A call that never made
        // its connection gives its booking back; any other keeps it.
        (Err(error @ ProviderError::Unsupported(_)), Some(call)) => {
            call.give_back().await;
            return Err(error.into());
        }
        (Err(ProviderError::Unreachable), Some(call)) => {
            call.give_back().await;
            return Err(GatewayError::OwnProviderUnavailable);
        }
        (Err(_), Some(_)) => return Err(GatewayError::OwnProviderUnavailable),
    };
    // The answer of a person's own provider that is not a success is one class of the contract. Its status and its body never
    // reach the caller, the log or a span: no fallback follows, whatever it said. Only a 401 refuses the key.
    if let Some(call) = &own
        && !(200..300).contains(&upstream.status)
    {
        return Err(match upstream.status {
            401 => {
                call.refused().await;
                call.give_back().await;
                GatewayError::OwnKeyRefused
            }
            429 => {
                call.give_back().await;
                GatewayError::OwnProviderLimited {
                    retry_after: upstream.retry_after,
                }
            }
            status @ 400..=499 => GatewayError::OwnProviderRejected { status },
            _ => GatewayError::OwnProviderUnavailable,
        });
    }
    obs.transport(upstream.transport);
    if upstream.transport != provider.target().transport {
        gateway.telemetry.upstream_fallback();
    }

    let mut upstream = upstream;
    // A person's own answer is read once, whole events at a time: what the provider's error says is replaced by one sentence, and the
    // call is counted by what the provider counted, as far as it can be read.
    let mut own_reported = true;
    if let Some(call) = own.take() {
        upstream.body = match upstream.body {
            UpstreamBody::Full(body) => {
                let mut seen = crate::own_keys::watch::Observed::default();
                if upstream.unreadable_usage {
                    seen.mark_unreadable();
                }
                let Some(clean) = crate::own_keys::watch::scrub_body(&body, &mut seen) else {
                    // A success that is not an answer: counted as the booking, never passed on.
                    call.settle(crate::own_keys::call::Outcome::default()).await;
                    return Err(GatewayError::OwnProviderUnavailable);
                };
                own_reported = seen.reported().is_some();
                // An unstreamed answer is counted before it is returned, so the next call of the same run sees it.
                call.settle(seen.outcome()).await;
                UpstreamBody::Full(clean)
            }
            UpstreamBody::Stream(stream) if assemble => {
                // The whole answer, from the stream: it stops with the caller (the stream is dropped), and what came is counted. The
                // read stops at the answer's last event: what a provider does after it is of no concern, and the caller is not made to
                // wait for it. The answer is counted before it is returned, so the next call of the same run sees it.
                let mut watched = crate::own_keys::watch::Watched::assembling(stream, call);
                while let Some(item) = watched.next().await {
                    if item.is_err() {
                        return Err(GatewayError::OwnProviderUnavailable);
                    }
                    if watched.ended() {
                        break;
                    }
                }
                watched.settle_now().await;
                own_reported = watched.reported().is_some();
                let Some(whole) = watched.whole() else {
                    return Err(GatewayError::OwnProviderUnavailable);
                };
                upstream.content_type = Some("application/json".to_owned());
                UpstreamBody::Full(whole)
            }
            UpstreamBody::Stream(stream) => {
                UpstreamBody::Stream(crate::own_keys::watch::Watched::new(stream, call).boxed())
            }
        };
    }
    // The provider's own refusal: logged at three levels (WARN with the identifiers of its error and no text, DEBUG with its
    // reason, TRACE with its body), and a body that is too long, or a model's unusable tool call, is not passed on as it came
    // (upstream_failure.rs).
    if !entry.is_own()
        && let UpstreamBody::Full(body) = &upstream.body
        && let Some(verdict) = crate::upstream_failure::judge(upstream.status, body)
    {
        crate::upstream_failure::log(provider.id(), upstream.status, &verdict, body);
        upstream.status = verdict.status.as_u16();
        if let Some(replacement) = verdict.body {
            upstream.content_type = Some("application/json".to_owned());
            upstream.body = UpstreamBody::Full(replacement);
        }
    }
    let status = StatusCode::from_u16(upstream.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let recorder = Recorder {
        gateway: Arc::clone(gateway),
        entry: Arc::clone(&entry),
        caller,
        event_id: crate::billing_id::new_billing_id(),
        operation,
        status: upstream.status,
        obs: std::mem::take(obs),
        slot,
    };
    // The id the debit goes under is told to the caller, but only of a call that can be metered and debited (the owner's
    // decision of 2026-12-06): a 2xx answer, on a gateway whose usage sink debits. A call that costs nothing has no debit.
    let billing = (status.is_success()
        && gateway.usage.debits()
        && entry.billing == crate::catalogue::Billing::Priced)
        .then(|| recorder.event_id.clone());
    let answer = match upstream.body {
        UpstreamBody::Full(body) => {
            let mut meta = ResponseMeta::from_body(&body);
            if !own_reported {
                // A usage that cannot be read is no count: no usage event.
                meta.usage = None;
            }
            let billing_id =
                billing.filter(|_| meta.usage.as_ref().is_some_and(crate::billing_id::bills));
            let body = match &billing_id {
                Some(id) => crate::billing_id::stamp_body(body, id),
                None => body,
            };
            recorder.finish(meta, None);
            if let Some(keep) = keep
                && status.is_success()
            {
                keep.persist_body(body.clone());
            }
            Answer::Full {
                status,
                content_type: upstream.content_type,
                body,
                billing_id,
            }
        }
        UpstreamBody::Stream(stream) => Answer::Stream {
            status,
            content_type: upstream.content_type,
            chunks: Box::new(Tapped {
                inner: stream,
                tap: UsageTap::new(),
                recorder: Some(recorder),
                capture: keep
                    .filter(|_| status.is_success())
                    .map(crate::responses::Capture::new),
                billing: billing.map(|id| Billing { id, raw: None }),
                error: None,
                done: false,
            }),
        },
    };
    Ok((answer, entry))
}

/// The Responses front door (`POST /v1/responses`): the body goes upstream as it came, and the answer comes back as
/// the provider's Responses SSE, its JSON, or the compact stream.
async fn proxy(
    gateway: &Arc<Gateway>,
    headers: &HeaderMap,
    signed: Option<SignedCall>,
    body: Bytes,
    obs: &mut CallObs,
) -> Result<Response, GatewayError> {
    // `Accept: application/cbor-seq` wins over the body (the owner, 2026-11-30): a caller that asks for
    // the compact stream gets it, so the call goes upstream streamed whatever `stream` says.
    let compact = wants_compact(headers);
    // A background create (ADR-AG-0001, decision 7) takes its place on this replica before anything else is asked.
    let mut permit = None;
    let admitted = admit(gateway, headers, signed, Stateful::Yes, || {
        let request = parse_expanded(&body)?;
        // Decided on the request that is parsed here and sent on, never on a second reading of the bytes.
        if crate::background::asks_for(&request)? {
            permit = Some(crate::background::admit(gateway, &request)?);
        }
        Ok(request.into())
    })
    .await?;
    // A background response runs after the request has ended, where nobody is left to be told a cap or a refused key.
    if permit.is_some() && admitted.is_own() {
        return Err(GatewayError::OwnModelUnsupported);
    }
    if let Some(permit) = permit {
        let response = crate::background::start(gateway, headers, admitted, permit, obs).await?;
        return Ok(response);
    }
    let (answer, entry) = dispatch(
        gateway,
        headers,
        admitted,
        Wire::Responses.operation(),
        compact,
        None,
        obs,
    )
    .await?;
    let (status, content_type, mut response) = match answer {
        Answer::Full {
            status,
            content_type,
            body,
            ..
        } => (status, content_type, Response::new(Body::from(body))),
        Answer::Stream {
            status,
            content_type,
            chunks,
        } => {
            let mut response = if compact {
                let body =
                    crate::compact::compact(chunks, entry.id.clone(), gateway.telemetry.clone());
                Response::new(Body::from_stream(body))
            } else {
                Response::new(Body::from_stream(
                    chunks
                        .stamping_raw()
                        .map_ok(|chunk| chunk.raw)
                        // An empty piece is no frame of the answer: over HTTP/2 it would leave as an empty DATA frame.
                        .try_filter(|raw| futures_util::future::ready(!raw.is_empty()))
                        .map_err(io::Error::other),
                ))
            };
            // Tell proxies in front not to hold the events back.
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            response
                .headers_mut()
                .insert("x-accel-buffering", HeaderValue::from_static("no"));
            if compact {
                // The media type takes no parameter; the layout's version is a header of its own. No
                // `Content-Encoding`, whatever `Accept-Encoding` says: the stream is not compressed.
                response.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static(adam_llm_stream::MEDIA_TYPE),
                );
                response.headers_mut().insert(
                    HeaderName::from_static(adam_llm_stream::VERSION_HEADER),
                    HeaderValue::from_static(adam_llm_stream::VERSION),
                );
                *response.status_mut() = status;
                return Ok(response);
            }
            (status, content_type, response)
        }
    };
    *response.status_mut() = status;
    if let Some(content_type) = content_type.and_then(|ct| HeaderValue::from_str(&ct).ok()) {
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, content_type);
    }
    Ok(response)
}

/// The caller's body as JSON, with the gateway's own `compaction` items turned back into their summary (ADR-AG-0001,
/// decision 9), before any upstream sees it.
fn parse_expanded(body: &[u8]) -> Result<Value, GatewayError> {
    let mut request: Value = serde_json::from_slice(body)
        .map_err(|_| GatewayError::InvalidRequest("the body is not JSON"))?;
    crate::compaction::expand(&mut request)?;
    Ok(request)
}

async fn compact(
    State(gateway): State<Arc<Gateway>>,
    signed: Option<Extension<SignedCall>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut obs = gateway.telemetry.begin(&headers, Wire::Responses);
    let signed = signed.map(|Extension(call)| call);
    match compact_proxy(&gateway, &headers, signed, &body, &mut obs).await {
        Ok(response) => response,
        Err(error) => {
            std::mem::take(&mut obs).finish(&Outcome {
                status: error.status().as_u16(),
                error_type: Some(error.code().to_owned()),
                meta: ResponseMeta::default(),
            });
            error.into_response()
        }
    }
}

/// The whole body of an answer that is not a stream. A stream here is a provider that did not do what the call asked.
fn whole(answer: Answer) -> Result<(StatusCode, Option<String>, Bytes), GatewayError> {
    match answer {
        Answer::Full {
            status,
            content_type,
            body,
            ..
        } => Ok((status, content_type, body)),
        Answer::Stream { .. } => Err(GatewayError::Upstream(ProviderError::Interrupted)),
    }
}

/// `POST {openai}/responses/compact` (ADR-AG-0001, decision 9). The same front steps as a create. A Responses
/// provider that declares `compact` is called as it is. Any other is asked, non-streamed, for a summary of the input,
/// and the answer is the user messages of the input and one `compaction` item. One usage event, `compact`.
async fn compact_proxy(
    gateway: &Arc<Gateway>,
    headers: &HeaderMap,
    signed: Option<SignedCall>,
    body: &[u8],
    obs: &mut CallObs,
) -> Result<Response, GatewayError> {
    const OPERATION: &str = "compact";
    let mut admitted = admit(gateway, headers, signed, Stateful::No, || {
        parse_expanded(body).map(Built::from)
    })
    .await?;
    let (status, content_type, body) = if admitted.provider.supports(ResponsesEndpoint::Compact) {
        let (answer, _) = dispatch(
            gateway,
            headers,
            admitted,
            OPERATION,
            false,
            Some(ResponsesEndpoint::Compact),
            obs,
        )
        .await?;
        whole(answer)?
    } else {
        let original = admitted.request.clone();
        admitted.request = crate::compaction::summarising_request(&original)?;
        let (answer, _) = dispatch(gateway, headers, admitted, OPERATION, false, None, obs).await?;
        let (status, content_type, body) = whole(answer)?;
        if !status.is_success() {
            // The provider's own refusal, as it came.
            (status, content_type, body)
        } else {
            let summary: Value = serde_json::from_slice(&body)
                .map_err(|_| GatewayError::Upstream(ProviderError::Interrupted))?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let compacted = crate::compaction::compacted_response(&original, &summary, now)
                .ok_or(GatewayError::Upstream(ProviderError::Interrupted))?;
            (
                status,
                Some("application/json".to_owned()),
                Bytes::from(compacted.to_string()),
            )
        }
    };
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    if let Some(content_type) = content_type.and_then(|ct| HeaderValue::from_str(&ct).ok()) {
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, content_type);
    }
    Ok(response)
}

/// What is needed to write the usage event of one call, wherever the call ends.
struct Recorder {
    gateway: Arc<Gateway>,
    entry: Arc<ModelEntry>,
    caller: Caller,
    event_id: String,
    /// The usage event's `operation`: the front door's word.
    operation: &'static str,
    status: u16,
    obs: CallObs,
    /// The call's slot of the in-flight cap (ADR-AG-0004), given back once the debit is queued, or when the call ends
    /// without one.
    slot: crate::in_flight::Slots,
}

impl Recorder {
    /// End the call. A 2xx answer with a usage count: hand the facts to the sink from a task of its
    /// own, so a slow sink never delays the caller. The gateway prices nothing. A 2xx answer without a
    /// count: nothing can be priced, and that is a metric and a warning, never a silent zero. A
    /// provider's error is not metered. The call's slot of the in-flight cap goes back after the usage event, and so the
    /// debit, has gone to the sink; with no event, at the end of this.
    fn finish(self, meta: ResponseMeta, error_type: Option<String>) {
        let Self {
            gateway,
            entry,
            caller,
            event_id,
            operation,
            status,
            obs,
            slot,
        } = self;
        // Metrics, warnings and spans name a person's own model `own`: never its name, its provider or the model the provider named.
        let own = entry.is_own();
        let label = if own { "own" } else { entry.id.as_str() };
        let mut meta = meta;
        if own {
            meta.model = None;
            // A count that cannot be read is no count, and a count of nothing is none: no usage event.
            if meta.usage.is_some_and(|u| {
                u.unreadable
                    || u.total_tokens
                        .max(u.input_tokens.saturating_add(u.output_tokens))
                        == 0
            }) {
                meta.usage = None;
            }
        }
        let trace = obs.trace_ids();
        if (200..300).contains(&status) {
            match meta.usage {
                None => {
                    gateway.telemetry.usage_missing(label);
                    // `kind`: the usage event's operation, a fixed word of the front door (`Wire::operation`), on the allow list
                    tracing::warn!(model = %label, kind = operation, event_id = %event_id, "a call ended without a usage count");
                }
                Some(usage) => {
                    let (duration_ms, first_token_ms) = obs.timings();
                    let billed_to = caller.billed();
                    let event = UsageEvent {
                        billing: entry.billing,
                        account_id: billed_to.account_id,
                        project: billed_to.project,
                        model: entry.id.clone(),
                        provider: entry.provider.clone(),
                        azp: billed_to.azp,
                        thread_id: billed_to.thread_id,
                        message_id: billed_to.message_id,
                        event_id,
                        // The debit's `occurredAt` (ADR-AG-0008): taken once, here, where the call is metered.
                        occurred_at: chrono::Utc::now(),
                        operation,
                        prompt_tokens: usage.input_tokens,
                        completion_tokens: usage.output_tokens,
                        total_tokens: usage.total_tokens,
                        cached_tokens: usage.cached_tokens,
                        cache_write_tokens: usage.cache_write_tokens,
                        reasoning_tokens: usage.reasoning_tokens,
                        duration_ms,
                        first_token_ms,
                        trace,
                        audio_ms: None,
                        billed_seconds: None,
                        upstream_audio_ms: None,
                        segments: None,
                        first_partial_ms: None,
                        input_chars: None,
                        audio_bytes: None,
                        voice: None,
                    };
                    spawn_record(&gateway, event, slot);
                }
            }
        }
        obs.finish(&Outcome {
            status,
            error_type,
            meta,
        });
    }
}

/// Hand `event` to the usage sink from a task of its own. `slot` is held until the sink has taken it: the debiting sink puts
/// the debit on its queue first, so the in-flight cap counts the call until its debit is queued (ADR-AG-0004).
pub(crate) fn spawn_record(
    gateway: &Arc<Gateway>,
    event: UsageEvent,
    slot: crate::in_flight::Slots,
) {
    let sink = Arc::clone(&gateway.usage);
    let telemetry = gateway.telemetry.clone();
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        telemetry.usage_sink_failure();
        return;
    };
    runtime.spawn(async move {
        let id = event.event_id.clone();
        if sink.record(event).await.is_err() {
            telemetry.usage_sink_failure();
            tracing::error!(event_id = %id, "a usage event was not kept");
        }
        drop(slot);
    });
}

/// The answer's stream, forwarded chunk for chunk. The tap reads each chunk after it is handed on
/// (it never holds one back); when the stream ends **or is dropped** (the caller went away), what was
/// seen is recorded, because the provider has billed us for it either way.
pub(crate) struct Tapped {
    inner: BoxStream<'static, Result<Chunk, ProviderError>>,
    tap: UsageTap,
    recorder: Option<Recorder>,
    /// Reads the terminal event for the response store, when the create is kept.
    capture: Option<crate::responses::Capture>,
    /// The call's `billing_id`, until it is known the call cannot have one.
    billing: Option<Billing>,
    error: Option<String>,
    done: bool,
}

/// What stamps the `billing_id` of a streamed call into its last event ([`crate::billing_id`]).
struct Billing {
    /// The call's `event_id`.
    id: String,
    /// Writes it into the Responses SSE bytes. Only a front door that forwards them has one ([`Tapped::stamping_raw`]); the
    /// others write their own `usage` from the events.
    raw: Option<crate::billing_id::Stamper>,
}

impl Billing {
    /// Stamp one chunk: the id goes into the terminal events, and into the bytes of the terminal event when they are forwarded.
    fn stamp(&mut self, chunk: &mut Chunk) {
        let terminal = chunk.events.iter().any(crate::event::Event::is_terminal);
        crate::billing_id::tag(&mut chunk.events, &self.id);
        if let Some(stamper) = self.raw.as_mut() {
            // A chunk with no bytes but events is the end of the stream: events that complete only there.
            let end = chunk.raw.is_empty() && !chunk.events.is_empty();
            chunk.raw = stamper.push(&chunk.raw, terminal, end);
        }
    }
}

impl Tapped {
    /// For a front door that forwards the provider's Responses SSE bytes (`raw`): the terminal event goes out with the call's
    /// `billing_id` in its `usage`, and what a response store or a background response keeps from it has it too. Whole events
    /// are passed on, so the end of an event waits for its last byte.
    pub(crate) fn stamping_raw(mut self: Box<Self>) -> Box<Self> {
        if let Some(billing) = self.billing.as_mut() {
            let id = billing.id.clone();
            billing.raw = Some(crate::billing_id::Stamper::new(id));
        }
        self
    }
}

impl Stream for Tapped {
    type Item = Result<Chunk, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.done {
            return Poll::Ready(None);
        }
        // What the gateway only counts (held-back bytes of a tool call) is fed to the counters and stops here: not a chunk for a front
        // door, not an end for the stamper, and not a frame on the wire. The next chunk is read at once.
        let polled = loop {
            match self.inner.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) if chunk.is_internal_only() => {
                    self.tap.feed(&chunk.events);
                }
                other => break other,
            }
        };
        match polled {
            Poll::Ready(Some(Ok(mut chunk))) => {
                if let Some(recorder) = self.recorder.as_mut() {
                    recorder.obs.first_chunk();
                }
                if let Some(billing) = self.billing.as_mut() {
                    billing.stamp(&mut chunk);
                }
                self.tap.feed(&chunk.events);
                if let Some(capture) = self.capture.as_mut() {
                    capture.feed(&chunk.raw);
                }
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(error))) => {
                self.error = Some("interrupted".to_owned());
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => {
                self.done = true;
                // What the stamper still holds is not an event of the answer (a comment, say): it goes out as it came.
                let rest = self
                    .billing
                    .as_mut()
                    .and_then(|billing| billing.raw.as_mut())
                    .and_then(crate::billing_id::Stamper::finish);
                match rest {
                    Some(raw) => {
                        if let Some(capture) = self.capture.as_mut() {
                            capture.feed(&raw);
                        }
                        Poll::Ready(Some(Ok(Chunk {
                            raw,
                            events: Vec::new(),
                        })))
                    }
                    None => Poll::Ready(None),
                }
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for Tapped {
    fn drop(&mut self) {
        // The answer's end, or the caller leaving after the terminal event: the response is written from a task of its own.
        if let Some(mut capture) = self.capture.take() {
            capture.finish();
        }
        if let Some(recorder) = self.recorder.take() {
            // A stream dropped before its end is a caller that went away, unless the provider cut it.
            let caller_left = self.error.is_none() && !self.done;
            let error = self
                .error
                .take()
                .or_else(|| (!self.done).then(|| "cancelled".to_owned()));
            // The caller left before the answer ended: the provider bills what it generated, so the counts
            // it gave so far are metered. A provider that cut or failed the call (`error` set) is not.
            let meta = if caller_left || recorder.entry.is_own() {
                // A call on a person's own key is counted by what the provider reported, partial or whole, whoever ended it.
                self.tap.finish_caller_left()
            } else {
                self.tap.finish()
            };
            recorder.finish(meta, error);
        }
    }
}

#[cfg(test)]
mod tapped_tests {
    use super::*;
    use crate::event::Event;

    fn held() -> Chunk {
        Chunk {
            raw: Bytes::new(),
            events: vec![Event::Held { bytes: 7 }],
        }
    }

    fn bytes(raw: &'static str) -> Chunk {
        Chunk {
            raw: Bytes::from_static(raw.as_bytes()),
            events: Vec::new(),
        }
    }

    fn tapped(chunks: Vec<Chunk>, billing: Option<Billing>) -> Tapped {
        Tapped {
            inner: futures_util::stream::iter(chunks.into_iter().map(Ok)).boxed(),
            tap: UsageTap::new(),
            recorder: None,
            capture: None,
            billing,
            error: None,
            done: false,
        }
    }

    /// A chunk that carries only internal events (the bytes of a tool call's arguments, held back) has no bytes for the caller: it never
    /// leaves `Tapped`, so no front door, stamper or wire sees it.
    #[tokio::test]
    async fn a_chunk_of_internal_events_alone_does_not_reach_a_front_door() {
        let out: Vec<_> = tapped(
            vec![held(), bytes("a"), held(), held(), bytes("b"), held()],
            None,
        )
        .collect()
        .await;
        let raws: Vec<_> = out
            .iter()
            .map(|c| c.as_ref().unwrap().raw.clone())
            .collect();
        assert_eq!(
            raws,
            vec![Bytes::from_static(b"a"), Bytes::from_static(b"b")]
        );
    }

    /// The stamper takes a chunk with no bytes but events for the end of the stream and sends everything it holds. A chunk of internal
    /// events must not end an event that is still half way.
    #[tokio::test]
    async fn an_internal_chunk_does_not_cut_an_event_the_stamper_holds() {
        let billing = Billing {
            id: "bid".to_owned(),
            raw: Some(crate::billing_id::Stamper::new("bid".to_owned())),
        };
        let out: Vec<_> = tapped(
            vec![bytes("event: a\ndata: {\"x\":"), held(), bytes("1}\n\n")],
            Some(billing),
        )
        .collect()
        .await;
        let raws: Vec<_> = out
            .iter()
            .map(|c| c.as_ref().unwrap().raw.clone())
            .filter(|raw| !raw.is_empty())
            .collect();
        assert_eq!(
            raws,
            vec![Bytes::from_static(b"event: a\ndata: {\"x\":1}\n\n")]
        );
    }
}

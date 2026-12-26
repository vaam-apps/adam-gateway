//! The signed-agent path (`identity.signedAgents`, off by default; the owner's decisions of 2026-12-03: "signed, direct to
//! gateway" and "the person's device-signed prompt pays"). An in-cluster cloud agent sends its model calls through
//! `another-signer`, which signs each one with the workload's request key and sends it **straight to the gateway**, not
//! through the edge. The call also carries the person's prompt envelope, made on the person's device, and the gateway checks
//! both with the edge's own verifier (`adam-request-verify`).
//!
//! A request is on this path when it carries `Request-Signature` or `Stream-Header`, or its `Content-Type` is of the signed
//! body wire (`application/vnd.another.cose+cbor-seq; v=1`, the only one: a body of at most 4096 bytes is one signed message,
//! a larger one a signed stream whose first two items are in `Stream-Header`). A call with no body keeps `Request-Signature`.
//! The old media type, an unknown `v` and a body of another form are refused (415 `unsupported_media_type`, or 401
//! `signature_refused`): nothing of the wire before this one is read. A refusal on this path is never JSON, whoever makes it:
//! the model's stream's error item for a caller that asks for the stream, else the wire's compact answer
//! ([`crate::signed_refusal`]). The edge consumes all of it and never forwards it, so a
//! request from the edge never carries it: it stays on the edge path (`x-edge-*`, [`crate::identity`]), and the prompt
//! headers mean nothing there.
//!
//! On this path, in this order (cheap before dear):
//!
//! 1. `Prompt-User-Signature` and `Prompt-Binding` are each there, once: else 401 `prompt_signature_required`. Nothing has
//!    been read from Redis yet.
//! 2. Both parse (the strict profile) and the SHA-256 of the binding is the envelope's `p`: else 403
//!    `prompt_signature_invalid`.
//! 3. The envelope's `iat` is at most 60 s ahead and at most `maxAgeSecs` old: else 403 `prompt_expired`. The agent parks
//!    its run on this one until the person sends a new message.
//! 4. The workload's signature, as the edge checks it: the sealed record under the edge's Redis prefix, the denylists, the
//!    gateway's own audience, the replay claim and the key's rate limit. A refusal is 401 `signature_refused`, 415
//!    `unsupported_media_type`, 429 `rate_limited`, 413 `request_too_large` or 503 `signature_unavailable`; the reason (for
//!    a signed body: also `config_mismatch` and `missing_config`) goes to the log, never to the caller. The record's kind is
//!    one of [`WORKLOAD_KINDS`], `agent` (the chat agent) or `orchestrator` (the orchestrator's workload leaf): else 403
//!    `agent_key_required`.
//! 5. The envelope's `kid` names a sealed record of purpose `prompt`, issued by the devices' class, of kind `phone`,
//!    `desktop`, `web` or `webhook`, inside its validity, with neither the key nor the person denylisted: else 403
//!    `prompt_signature_invalid` (503 `signature_unavailable` when Redis does not answer).
//! 6. The envelope's signature verifies under that key, for use 2 and `prompt.audience`: else 403 `prompt_signature_invalid`.
//!
//! The caller is then the person: `account_id` is the prompt record's `sub`, and `azp` is the workload record's `device`
//! (`chat` for the agent; `<namespace>/<serviceaccount>` for the orchestrator's leaf). The thread and the message the binding names go to the log and the usage event. The identity
//! headers a request carries (`x-edge-*`, `x-account-id`), the run id and both prompt headers are removed before the call
//! goes on, so the provider never sees them.
//!
//! **No replay claim on the envelope.** One envelope covers every model call of its run until it expires (the owner's
//! decision of 2026-12-03); reuse is by design. The accepted risk is that a compromised agent can reuse it inside its thread
//! until then. The workload's own signature is claimed once, as always.
//!
//! **Replay claims share the edge's prefix.** One `keyPrefix` (default `edge:`) is used for every key: the records and the
//! denylists must be the edge's, the claim reads the denylists in the same round trip, and a signed body names no
//! audience, so a shared replay set is what keeps one signed body from being spent at both the edge and the gateway. A
//! request signature names the gateway's audience and never verifies at the edge, so sharing costs nothing there.

use std::sync::Arc;
use std::time::Duration;

use adam_request_verify::cbor::text;
use adam_request_verify::cose::{self, Binding, MAX_BINDING, USE_PROMPT, sha256};
use adam_request_verify::error::Reason;
use adam_request_verify::verify::{Plan, Policy, ReqView, Verifier, is_signed_body};
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, header};
use axum::middleware::Next;
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use http_body_util::BodyExt as _;

use crate::identity::Caller;
use crate::project::access::ProjectAccess;
use crate::project::pledge::{Pledge, PledgeError, PledgeVerifier, USE_PLEDGE};
use crate::project::{self, PROJECT_PLEDGE, ProjectCall, ProjectRefusal};

/// The person's prompt envelope: a `COSE_Sign1` that attaches `p`, base64url.
pub const PROMPT_SIGNATURE: &str = "prompt-user-signature";
/// What `p` stands for: the CBOR array whose SHA-256 the envelope signs, base64url.
pub const PROMPT_BINDING: &str = "prompt-binding";
/// The run id the agent sends for correlation. It names nobody, and it is removed before the call goes on.
pub const RUN_ID: &str = "x-run-id";
/// The kinds of workload key that may sign a call here: the chat agent's (`agent`) and the orchestrator's workload leaf
/// (`orchestrator`). A closed list, as the record's `kind` is a word of the identity provider's; any other kind is refused.
pub const WORKLOAD_KINDS: [&str; 2] = ["agent", "orchestrator"];
/// The kinds of key that may sign a prompt envelope. A closed list, as the record's `kind` is a word of the identity provider's.
const PROMPT_KINDS: [&str; 5] = ["phone", "phone-direct", "desktop", "web", "webhook"];
/// Whether a workload's name may go into a log line and a usage event: an id's characters ([`crate::identity::usable`]),
/// or a `<namespace>/<serviceaccount>` name, as the orchestrator's leaf has, with its one slash.
fn workload_name_usable(name: &str) -> bool {
    match name.split_once('/') {
        None => crate::identity::usable(name),
        Some((namespace, account)) => {
            crate::identity::usable(namespace)
                && crate::identity::usable(account)
                && name.len() <= 128
        }
    }
}
/// The longest `Prompt-User-Signature` read (base64url characters). An envelope is about 180.
const MAX_ENVELOPE_B64: usize = 1024;
/// The longest `Prompt-Binding` read (base64url characters): [`MAX_BINDING`] bytes.
const MAX_BINDING_B64: usize = MAX_BINDING.div_ceil(3) * 4;
/// How far ahead of the gateway's clock an envelope's `iat` may be, seconds.
const IAT_AHEAD_SECS: i64 = 60;

/// Why the signed path refused a call. A closed set: each is a status and a slug ([`crate::error::GatewayError::Signed`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignedRefusal {
    /// A prompt header is missing, repeated or empty.
    PromptRequired,
    /// The envelope or the binding does not parse, does not match, or its key is not one that may sign a prompt.
    PromptInvalid,
    /// The envelope is older than `maxAgeSecs`, or issued in the future.
    PromptExpired,
    /// The signature, the record or the replay claim refused it.
    Signature,
    /// The key is over its rate limit.
    RateLimited,
    /// The body is over the limit.
    TooLarge,
    /// The `Content-Type` is not `application/vnd.another.cose+cbor-seq; v=1` (an unknown `v`, or the wire before it).
    UnsupportedMediaType,
    /// Redis did not answer, or the check took too long.
    Unavailable,
    /// The key's record is not of kind `agent`.
    NotAnAgent,
    /// The call names a project it may not count for ([`crate::project`]), or projects are off.
    ProjectRefused,
    /// The project has no statement in force.
    ProjectPledgeRequired,
    /// The orchestrator did not say who is of the project.
    ProjectUnavailable,
}

/// The outcome of the signed path, for the handler: the caller, or why there is none. The handler reads it in place of
/// the edge's headers.
#[derive(Clone, Debug)]
pub struct SignedCall(pub Result<Caller, SignedRefusal>);

/// The signed-agent path: the verifier and the audiences it checks.
pub struct SignedAgents {
    verifier: Verifier,
    audience: String,
    prompt_audience: String,
    max_age_secs: i64,
    max_body: u64,
    verify_timeout: Duration,
    any_agent_workloads: Vec<String>,
    projects: Option<Arc<dyn ProjectAccess>>,
}

/// What [`SignedAgents::new`] needs beside its verifier.
#[derive(Clone, Debug)]
pub struct SignedAgentsSettings {
    /// The audience a request signature must name: the gateway's.
    pub audience: String,
    /// The audience a prompt envelope must name: the API origin the person's device signed for.
    pub prompt_audience: String,
    /// The oldest an envelope's `iat` may be, seconds.
    pub max_age_secs: i64,
    /// The largest body, plain or signed (a stream, or a single message of at most 4096 bytes).
    pub max_body: u64,
    /// The whole signature check's budget: the workload's signature and the person's envelope together.
    pub verify_timeout: Duration,
    /// The workloads that may present an envelope the person signed for another agent (ADR-0079). Any other workload's
    /// name must be the binding's `agent`.
    pub any_agent_workloads: Vec<String>,
}

/// A prompt envelope that passed steps 1 to 3: it parses, matches its binding and is inside its window. Its signature is
/// not checked yet.
struct Prompt {
    msg: cose::Msg,
    binding: Binding,
}

impl SignedAgents {
    /// The signed path over `verifier` (records under the edge's prefix).
    #[must_use]
    pub fn new(verifier: Verifier, settings: SignedAgentsSettings) -> Self {
        Self {
            verifier,
            audience: settings.audience,
            prompt_audience: settings.prompt_audience,
            max_age_secs: settings.max_age_secs,
            max_body: settings.max_body,
            verify_timeout: settings.verify_timeout,
            any_agent_workloads: settings.any_agent_workloads,
            projects: None,
        }
    }

    /// Take the calls of shared projects, asking `access` who is of one. Without it a call that names a project is refused.
    #[must_use]
    pub fn with_projects(mut self, access: Arc<dyn ProjectAccess>) -> Self {
        self.projects = Some(access);
        self
    }

    /// The project a call names, or `None` when it names none. The header there is always a project call: one that cannot be
    /// read, or that is there twice, is refused and never becomes the sender's own.
    async fn project(
        &self,
        headers: &HeaderMap,
        thread: &str,
        sender: &str,
    ) -> Result<Option<ProjectCall>, SignedRefusal> {
        if !headers.contains_key(PROJECT_PLEDGE) {
            return Ok(None);
        }
        let Some(access) = &self.projects else {
            tracing::info!(reason = "off", "a project call was refused");
            return Err(SignedRefusal::ProjectRefused);
        };
        let statement = one(headers, PROJECT_PLEDGE);
        project::resolve(access.as_ref(), statement, Some(thread), sender)
            .await
            .map(Some)
            .map_err(|refusal| {
                tracing::info!(reason = ?refusal, "a project call was refused");
                match refusal {
                    ProjectRefusal::Refused => SignedRefusal::ProjectRefused,
                    ProjectRefusal::NoPledge => SignedRefusal::ProjectPledgeRequired,
                    ProjectRefusal::Unavailable => SignedRefusal::ProjectUnavailable,
                }
            })
    }

    /// Steps 1 to 3: the prompt headers, cheap before dear.
    fn read_prompt(&self, headers: &HeaderMap) -> Result<Prompt, SignedRefusal> {
        let (Some(envelope), Some(binding)) =
            (one(headers, PROMPT_SIGNATURE), one(headers, PROMPT_BINDING))
        else {
            return Err(SignedRefusal::PromptRequired);
        };
        if envelope.len() > MAX_ENVELOPE_B64 || binding.len() > MAX_BINDING_B64 {
            return Err(SignedRefusal::PromptInvalid);
        }
        let decode = |value: &str| URL_SAFE_NO_PAD.decode(value).ok();
        let (Some(envelope), Some(binding)) = (decode(envelope), decode(binding)) else {
            return Err(SignedRefusal::PromptInvalid);
        };
        let msg = cose::parse(&envelope, true).map_err(|_| SignedRefusal::PromptInvalid)?;
        let bound = Binding::parse(&binding).map_err(|_| SignedRefusal::PromptInvalid)?;
        if msg.payload.as_deref() != Some(sha256(&binding).as_slice()) {
            return Err(SignedRefusal::PromptInvalid);
        }
        let now = self.verifier.now();
        if msg.iat > now.saturating_add(IAT_AHEAD_SECS)
            || msg.iat < now.saturating_sub(self.max_age_secs)
        {
            return Err(SignedRefusal::PromptExpired);
        }
        Ok(Prompt {
            msg,
            binding: bound,
        })
    }

    /// Decide on a signed request, and give back the body the handler reads: the plain body, or the content of a signed
    /// stream.
    async fn decide(
        &self,
        parts: &axum::http::request::Parts,
        body: Body,
    ) -> (Result<Caller, SignedRefusal>, Bytes, Option<String>) {
        let prompt = match self.read_prompt(&parts.headers) {
            Ok(prompt) => prompt,
            Err(refusal) => {
                tracing::info!(reason = "prompt", "a signed call was refused");
                return (Err(refusal), Bytes::new(), None);
            }
        };
        // One budget for both signatures: the workload's and the person's.
        let deadline = tokio::time::Instant::now() + self.verify_timeout;
        let checked = tokio::time::timeout_at(deadline, self.verify(parts, body)).await;
        let (identity, bytes, content_type) = match checked {
            Ok(Ok(verified)) => verified,
            Ok(Err(reason)) => {
                tracing::info!(reason = reason.as_str(), "a signed call was refused");
                return (Err(refused(reason)), Bytes::new(), None);
            }
            Err(_elapsed) => {
                tracing::warn!(reason = "timeout", "a signed call was refused");
                return (Err(SignedRefusal::Unavailable), Bytes::new(), None);
            }
        };
        if !WORKLOAD_KINDS.contains(&identity.kind.as_str()) {
            tracing::info!(
                reason = "kind",
                "a signed call was refused: the key is not a workload's"
            );
            return (Err(SignedRefusal::NotAnAgent), Bytes::new(), None);
        }
        // An unusable workload name is the workload's fault, never the person's.
        if !workload_name_usable(&identity.device) {
            tracing::warn!(
                reason = "id",
                "a signed call was refused: the workload's record names an id that cannot be logged"
            );
            return (Err(SignedRefusal::NotAnAgent), Bytes::new(), None);
        }
        // The envelope is bound to the agent it was signed for (ADR-0079): only a listed workload may carry another's.
        if prompt.binding.agent != identity.device
            && !self.any_agent_workloads.contains(&identity.device)
        {
            tracing::info!(
                reason = "agent",
                "a signed call was refused: the prompt was signed for another agent"
            );
            return (Err(SignedRefusal::PromptInvalid), Bytes::new(), None);
        }
        let person = tokio::time::timeout_at(deadline, self.person(&prompt)).await;
        let account_id = match person {
            Ok(Ok(account_id)) => account_id,
            Ok(Err(reason)) => {
                tracing::info!(reason = reason.as_str(), "a prompt envelope was refused");
                return (Err(prompt_refused(reason)), Bytes::new(), None);
            }
            Err(_elapsed) => {
                tracing::warn!(reason = "timeout", "a prompt envelope was refused");
                return (Err(SignedRefusal::Unavailable), Bytes::new(), None);
            }
        };
        // `azp` and the ids ride on a usage event and a log line: only an id's characters go there.
        if !crate::identity::usable(&account_id) {
            tracing::warn!(
                reason = "id",
                "a signed call was refused: a record names an id that cannot be billed or logged"
            );
            return (Err(SignedRefusal::PromptInvalid), Bytes::new(), None);
        }
        let project = match self
            .project(&parts.headers, &prompt.binding.thread, &account_id)
            .await
        {
            Ok(project) => project,
            Err(refusal) => return (Err(refusal), Bytes::new(), None),
        };
        let id = |value: String| crate::identity::usable(&value).then_some(value);
        let caller = Caller {
            // The `sub` of the person's prompt record, which this path verified: the one person id of the call.
            person_id: Some(account_id.clone()),
            account_id,
            azp: Some(identity.device),
            thread_id: id(prompt.binding.thread),
            message_id: id(prompt.binding.msg),
            project,
        };
        tracing::info!(
            thread_id = caller.thread_id.as_deref().unwrap_or("-"),
            message_id = caller.message_id.as_deref().unwrap_or("-"),
            "a signed agent call is billed to the person who signed its prompt, or to its project's owner"
        );
        (Ok(caller), bytes, content_type)
    }

    /// Admit a call of one workload kind with no person's prompt: the internal API of the own keys. The workload's signature
    /// is checked as in step 4 and the record's kind must be `kind`; the body is the signer's, opened.
    ///
    /// # Errors
    /// [`crate::own_keys::internal::Refusal`]: a bad or missing signature is `Unauthenticated`, another kind of workload is
    /// `Forbidden`, and an identity store that does not answer is `Unavailable`.
    pub async fn admit_workload(
        &self,
        parts: &axum::http::request::Parts,
        body: Body,
        kind: &str,
    ) -> Result<(Bytes, Option<String>), crate::own_keys::internal::Refusal> {
        use crate::own_keys::internal::Refusal;
        let checked = tokio::time::timeout(self.verify_timeout, self.verify(parts, body)).await;
        let (identity, bytes, content_type) = match checked {
            Ok(Ok(verified)) => verified,
            Ok(Err(reason)) => {
                tracing::info!(reason = reason.as_str(), "an internal call was refused");
                return Err(match refused(reason) {
                    SignedRefusal::Unavailable => Refusal::Unavailable,
                    SignedRefusal::RateLimited => Refusal::RateLimited,
                    SignedRefusal::TooLarge => Refusal::TooLarge,
                    SignedRefusal::UnsupportedMediaType => Refusal::UnsupportedMediaType,
                    _ => Refusal::Unauthenticated,
                });
            }
            Err(_elapsed) => return Err(Refusal::Unavailable),
        };
        if identity.kind != kind {
            tracing::info!(
                reason = "kind",
                "an internal call was refused: not the orchestrator's workload"
            );
            return Err(Refusal::Forbidden);
        }
        Ok((bytes, content_type))
    }

    /// Steps 5 and 6: the person's record and the envelope's signature. The account is the record's `sub`.
    async fn person(&self, prompt: &Prompt) -> Result<String, Reason> {
        let record = self
            .verifier
            .prompt_record(&prompt.msg.kid, &PROMPT_KINDS)
            .await?;
        prompt
            .msg
            .verify(&record.key, USE_PROMPT, vec![text(&self.prompt_audience)])?;
        Ok(record.sub.clone())
    }

    /// The edge's check, for the gateway's audience. The address is not counted: the peer is the signer's pod, never the
    /// agent's caller.
    async fn verify(
        &self,
        parts: &axum::http::request::Parts,
        body: Body,
    ) -> Result<(adam_request_verify::verify::Identity, Bytes, Option<String>), Reason> {
        let view = ReqView {
            method: parts.method.as_str(),
            addr: None,
            path: parts.uri.path(),
            query: parts.uri.query(),
            request_signature: one(&parts.headers, "request-signature"),
            stream_header: one(&parts.headers, "stream-header"),
            content_type: parts
                .headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            has_body: !axum::body::HttpBody::is_end_stream(&body),
            content_length: parts
                .headers
                .get(header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse().ok()),
        };
        let policy = Policy {
            audience: &self.audience,
            max_body: self.max_body,
            max_stream: self.max_body,
        };
        match self.verifier.admit(&view, &policy).await? {
            Plan::Done(identity) => Ok((identity, Bytes::new(), None)),
            Plan::Buffer(pending) => {
                let max = usize::try_from(pending.max).unwrap_or(usize::MAX);
                let bytes = axum::body::to_bytes(body, max)
                    .await
                    .map_err(|_| Reason::TooLarge)?;
                let identity = pending.finish(&self.verifier, &bytes).await?;
                Ok((identity, bytes, None))
            }
            Plan::Message(pending) => {
                let max = usize::try_from(pending.max).unwrap_or(usize::MAX);
                let bytes = axum::body::to_bytes(body, max)
                    .await
                    .map_err(|_| Reason::TooLarge)?;
                let message = pending.finish(&self.verifier, &bytes).await?;
                Ok((
                    message.identity,
                    Bytes::from(message.body),
                    Some(message.content_type),
                ))
            }
            Plan::Stream(plan) => {
                let mut stream = plan.body;
                let mut body = body;
                let mut content = Vec::new();
                while let Some(frame) = body.frame().await {
                    let frame = frame.map_err(|_| Reason::Truncated)?;
                    let Ok(data) = frame.into_data() else {
                        continue;
                    };
                    for chunk in stream.push(&data)? {
                        content.extend_from_slice(&chunk);
                    }
                }
                stream.finish()?;
                Ok((plan.identity, Bytes::from(content), Some(plan.content_type)))
            }
        }
    }
}

/// The kinds of key that may sign a pledge: a person's own devices. A `webhook` key signs what arrives from another messenger,
/// which nobody agreed to payments with.
const PLEDGE_KINDS: [&str; 4] = ["phone", "phone-direct", "desktop", "web"];

#[async_trait::async_trait]
impl PledgeVerifier for SignedAgents {
    async fn signer(&self, pledge: &Pledge) -> Result<String, PledgeError> {
        let refused = |reason: Reason| {
            tracing::info!(
                reason = reason.as_str(),
                "a project's statement was refused"
            );
            match prompt_refused(reason) {
                SignedRefusal::Unavailable => PledgeError::Unavailable,
                _ => PledgeError::Refused,
            }
        };
        let msg = cose::parse(&pledge.statement, true).map_err(refused)?;
        // A statement has no end, but it is not from tomorrow either: its revision is bounded by its own time, and one signed far
        // ahead would refuse every later statement of the project, the next owner's too.
        if msg.iat > self.verifier.now().saturating_add(IAT_AHEAD_SECS) {
            return Err(refused(Reason::Expired));
        }
        let record = self
            .verifier
            .prompt_record(&msg.kid, &PLEDGE_KINDS)
            .await
            .map_err(refused)?;
        msg.verify(&record.key, USE_PLEDGE, vec![text(&self.prompt_audience)])
            .map_err(refused)?;
        Ok(record.sub.clone())
    }
}

/// The value of `name` when it is there exactly once and is text.
fn one<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    match (values.next(), values.next()) {
        (Some(value), None) => value.to_str().ok().filter(|v| !v.is_empty()),
        _ => None,
    }
}

/// Why the prompt's record or signature refused: Redis not answering is the gateway's, any other is the envelope's.
fn prompt_refused(reason: Reason) -> SignedRefusal {
    match reason {
        Reason::Unavailable | Reason::Timeout | Reason::Saturated => SignedRefusal::Unavailable,
        // A certificate that ran out inside the envelope's window parks the run, as an old envelope does.
        Reason::Expired => SignedRefusal::PromptExpired,
        _ => SignedRefusal::PromptInvalid,
    }
}

fn refused(reason: Reason) -> SignedRefusal {
    match reason {
        Reason::TooLarge | Reason::Oversize => SignedRefusal::TooLarge,
        Reason::UnsupportedMediaType => SignedRefusal::UnsupportedMediaType,
        Reason::Unavailable | Reason::Timeout | Reason::Saturated => SignedRefusal::Unavailable,
        Reason::RateLimited(_) => SignedRefusal::RateLimited,
        _ => SignedRefusal::Signature,
    }
}

/// Whether a header name carries an identity the edge stamps, or the signed path's own headers.
fn is_identity(name: &str) -> bool {
    name.starts_with("x-edge-")
        || matches!(
            name,
            "x-account-id"
                | "x-oidc-azp"
                | RUN_ID
                | PROMPT_SIGNATURE
                | PROMPT_BINDING
                | PROJECT_PLEDGE
                | "request-signature"
                | "stream-header"
        )
}

/// The middleware of the signed path. A request with no signature goes on untouched (the edge path).
pub async fn admit(
    State(signed): State<Arc<SignedAgents>>,
    request: Request,
    next: Next,
) -> Response {
    let signed_request = request.headers().contains_key("request-signature")
        || request.headers().contains_key("stream-header")
        || is_signed_body(
            request
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
        );
    if !signed_request {
        return next.run(request).await;
    }
    // the form of a refusal: the model's stream for a caller that asks for it, the wire's compact answer for the rest
    let stream = crate::api::accepts(request.headers(), &[adam_llm_stream::MEDIA_TYPE]);
    let (mut parts, body) = request.into_parts();
    let (outcome, bytes, content_type) = signed.decide(&parts, body).await;
    let names: Vec<HeaderName> = parts
        .headers
        .keys()
        .filter(|name| is_identity(name.as_str()))
        .cloned()
        .collect();
    for name in names {
        parts.headers.remove(&name);
    }
    parts.headers.remove(header::CONTENT_LENGTH);
    if let Some(content_type) = content_type
        && let Ok(value) = HeaderValue::from_str(&content_type)
    {
        parts.headers.insert(header::CONTENT_TYPE, value);
    }
    parts.extensions.insert(SignedCall(outcome));
    let response = next
        .run(Request::from_parts(parts, Body::from(bytes)))
        .await;
    // a caller on the signed wire is never answered JSON, whoever refused it (`crate::signed_refusal`)
    crate::signed_refusal::write(response, stream).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_identity_headers_and_the_signed_paths_own_are_dropped() {
        for name in [
            "x-edge-verified",
            "x-edge-sub",
            "x-account-id",
            "x-oidc-azp",
            "x-run-id",
            "prompt-user-signature",
            "prompt-binding",
            "project-pledge",
            "request-signature",
            "stream-header",
        ] {
            assert!(is_identity(name), "{name}");
        }
        for name in ["accept", "openai-beta", "traceparent", "content-type"] {
            assert!(!is_identity(name), "{name}");
        }
    }

    #[test]
    fn a_binding_of_a_kilobyte_fits_its_header_bound() {
        assert_eq!(MAX_BINDING_B64, 1368);
    }
}

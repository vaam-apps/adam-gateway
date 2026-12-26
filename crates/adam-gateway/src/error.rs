//! What a caller sees when a call is refused: OpenAI's error body, `{"error": {...}}`, with a status
//! that says who is at fault, or Anthropic's (`{"type": "error", "error": {...}}`) on the Messages front door. No
//! error carries a prompt, a key or an account.

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use adam_llm_stream::ErrorClass;

use crate::limits::LimitScope;
use crate::provider::ProviderError;
use crate::signed_agents::SignedRefusal;

/// Every refusal the gateway itself makes. A provider's own error (a 4xx or 5xx it answered) is passed
/// through as it came and is not one of these.
#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    /// The request is not a JSON object with a `model`.
    #[error("invalid request: {0}")]
    InvalidRequest(&'static str),
    /// No such model in the catalogue.
    #[error("the model does not exist")]
    ModelNotFound(String),
    /// The model's provider does not speak this endpoint's wire, and the first slice translates nothing.
    #[error("the endpoint is not served for this model")]
    UnsupportedWire,
    /// No trusted identity came with the request.
    #[error("no caller identity")]
    MissingIdentity,
    /// The account's balance is spent (enforcing mode only).
    #[error("budget exhausted")]
    BudgetExhausted,
    /// The call is of a shared project and its owner does not pay for it now ([`crate::project`], ADR-AG-0013, proposed).
    #[error("the project's owner does not pay for this call now")]
    ProjectStopped(crate::budget::ProjectStop),
    /// The project already has `projects.maxInFlight` metered calls in flight.
    #[error("project busy")]
    ProjectBusy {
        /// The most calls one project runs at once.
        max: u64,
    },
    /// The balance could not be read, and the gateway enforces (fail closed).
    #[error("budget unavailable")]
    BudgetUnavailable,
    /// The model's rate limit is spent, for the person or for everybody.
    #[error("rate limited")]
    RateLimited {
        /// The catalogue id.
        model: String,
        /// Whose count is over.
        scope: LimitScope,
        /// Seconds until the window ends.
        retry_after: u64,
    },
    /// The rate limit's counters, or the count of calls in flight, could not be read, and the gateway fails closed.
    #[error("rate limit unavailable")]
    LimitUnavailable,
    /// A call names a person's own model and the store of the person's keys, caps and counters does not answer. The call is
    /// never made on a guess: an unreadable cap is not "no cap", and an unreadable entry is not "no key".
    #[error("own key unavailable")]
    OwnKeyUnavailable,
    /// The provider said 401 to a person's own key. The key is marked refused; no call is made until a new key passes its
    /// check. Never a fallback to a platform key or model.
    #[error("own key refused")]
    OwnKeyRefused,
    /// The provider said 429 to a person's own key. Its `Retry-After`, in whole seconds, passes through.
    #[error("own provider limited")]
    OwnProviderLimited {
        /// Seconds, when the provider gave a number.
        retry_after: Option<u64>,
    },
    /// The provider failed, timed out or answered what the gateway does not pass on, for a person's own key. Its words never
    /// leave the gateway.
    #[error("own provider unavailable")]
    OwnProviderUnavailable,
    /// The daily token cap of a person's own key is reached. Refused before the provider is asked.
    #[error("own key cap reached")]
    OwnKeyCapReached {
        /// The provider id (`openai`).
        provider: &'static str,
        /// The provider's name as a person reads it (`OpenAI`).
        name: &'static str,
        /// The next 00:00:00 UTC, RFC 3339.
        resets_at: String,
        /// Seconds until then.
        retry_after: u64,
    },
    /// The provider answered a 4xx that is not 401 or 429 (a bad request, a model it will not run, a moderation): the caller's request.
    /// Our own sentence and the provider's status; never the provider's words.
    #[error("own provider rejected the request")]
    OwnProviderRejected {
        /// The provider's status.
        status: u16,
    },
    /// This door does not serve a person's own models.
    #[error("own models are not served on this endpoint")]
    OwnModelUnsupported,
    /// The person already has `budget.maxInFlight` metered calls in flight (ADR-AG-0004).
    #[error("too many calls in flight")]
    TooManyInFlight {
        /// The cap.
        max: u64,
    },
    /// The model's provider already runs `providers[].maxConcurrent` calls: its slots are full (ADR-AG-NNNN, proposed). Not the
    /// person's own cap ([`Self::TooManyInFlight`]) and not a rate limit: nobody is over a limit, the model is busy.
    #[error("model busy")]
    ModelBusy {
        /// The catalogue id.
        model: String,
        /// Seconds the caller is told to wait.
        retry_after: u64,
    },
    /// A file or image of the call is refused, or could not be read (ADR-AG-0009). The refusal names the limit it passed, never
    /// a name, bytes or text.
    #[error("input file refused: {}", .0.code())]
    File(crate::files::FileRefusal),
    /// The provider did not answer.
    #[error("upstream: {0}")]
    Upstream(#[from] ProviderError),
    /// The call asks for a `reasoning.effort` the model's catalogue entry does not list.
    #[error("reasoning effort not supported by the model")]
    UnsupportedReasoningEffort {
        /// The catalogue id.
        model: String,
        /// The effort asked for.
        effort: String,
        /// The efforts the model lists.
        supported: Vec<String>,
    },
    /// The model's upstream cannot count input tokens and the catalogue names no tokenizer to count them locally
    /// (`POST {openai}/responses/input_tokens`).
    #[error("input tokens cannot be counted for the model")]
    InputTokensUnsupported(String),
    /// The signed-agent path refused the call ([`crate::signed_agents`]).
    #[error("signed call refused")]
    Signed(SignedRefusal),
    /// An `agc1.` compaction item that does not decode (ADR-AG-0001, decision 9).
    #[error("invalid compaction item")]
    InvalidCompactionItem,
    /// A `compaction` item that is not the gateway's, sent to an upstream that is not a Responses one.
    #[error("compaction item unsupported by the provider")]
    CompactionItemUnsupported,
    /// The file names no `responses.store`, so the stateful endpoints cannot answer (ADR-AG-0001).
    #[error("response store disabled")]
    ResponseStoreDisabled,
    /// No stored response with this id for this account. Another account's id is the same answer, never a 403.
    #[error("response not found")]
    ResponseNotFound(String),
    /// The response store did not answer.
    #[error("response store unavailable")]
    ResponseStoreUnavailable,
    /// A query parameter that is not valid.
    #[error("invalid query parameter")]
    InvalidQuery {
        /// The parameter's name.
        param: &'static str,
        /// What is expected.
        expected: &'static str,
    },
    /// `stream=true` on a retrieve of a response that is not a background one: it has no event log to replay.
    #[error("streaming a stored response is not supported")]
    StreamNotSupported,
    /// `GET …/context` of a response with no usage: a background one still running, or one that ended before the
    /// provider counted it (ADR-AG-0007). The total cannot be stated.
    #[error("the response has no usage")]
    ContextUnavailable(String),
    /// `background: true` on a gateway with no `responses.store` (ADR-AG-0001, decision 2).
    #[error("background needs a response store")]
    BackgroundRequiresStore,
    /// This replica already runs `responses.background.maxRunning` background responses (ADR-AG-0001, decision 7).
    #[error("background capacity reached")]
    BackgroundCapacity,
    /// A cancel of a response that was not a background one (ADR-AG-0001, decision 8).
    #[error("not a background response")]
    NotBackground(String),
    /// The endpoint exists in the contract and is a later slice.
    #[error("not implemented yet: {0}")]
    NotImplemented(&'static str),
    /// The speech door refuses the request or its audio (`transcriptions.rs`): a stable `code`, the form's field in `param` when
    /// there is one, and a fixed sentence. No value of the request is repeated.
    #[error("audio request refused")]
    Audio(crate::transcriptions::AudioRefusal),
    /// The legacy Chat Completions front door refuses a field it cannot carry (`completions.rs`): a stable `code`
    /// (`unknown_parameter`, `unsupported_parameter`, `invalid_parameter`, `server_state_unsupported`), the field in
    /// `param` and a fixed reason. No value of the request is repeated.
    #[error("chat completions request refused")]
    ChatRefused {
        /// The stable `error.code`.
        code: &'static str,
        /// The field, cut to 64 characters of a safe set.
        param: String,
        /// Why, a fixed sentence.
        why: &'static str,
    },
}

impl GatewayError {
    fn parts(&self) -> (StatusCode, &'static str, &'static str, Option<&str>, String) {
        // (status, type, code, param, message)
        match self {
            Self::InvalidRequest(why) => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "invalid_request",
                None,
                format!("The request is not valid: {why}."),
            ),
            Self::Audio(refusal) => (
                StatusCode::from_u16(refusal.status).unwrap_or(StatusCode::BAD_REQUEST),
                "invalid_request_error",
                refusal.code,
                (!refusal.param.is_empty()).then_some(refusal.param),
                refusal.message.clone(),
            ),
            Self::File(refusal) => {
                let status = StatusCode::from_u16(refusal.status()).unwrap_or(StatusCode::BAD_REQUEST);
                let kind = if status == StatusCode::SERVICE_UNAVAILABLE {
                    "service_unavailable"
                } else {
                    "invalid_request_error"
                };
                (status, kind, refusal.code(), Some("input"), refusal.message())
            }
            Self::ModelNotFound(model) => (
                StatusCode::NOT_FOUND,
                "invalid_request_error",
                "model_not_found",
                Some("model"),
                format!("The model `{model}` does not exist or you do not have access to it."),
            ),
            Self::UnsupportedWire => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "endpoint_not_supported_for_model",
                Some("model"),
                "This model is not served on this endpoint. Use the endpoint listed for it in the model list."
                    .to_owned(),
            ),
            Self::InputTokensUnsupported(model) => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "input_tokens_unsupported",
                Some("model"),
                format!(
                    "Input tokens cannot be counted for the model `{model}`: its provider does not count them and no tokenizer is set for it."
                ),
            ),
            Self::UnsupportedReasoningEffort {
                model,
                effort,
                supported,
            } => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "reasoning_effort_not_supported",
                Some("reasoning.effort"),
                format!(
                    "The model `{model}` does not take `reasoning.effort` = `{}`. It takes: {}.",
                    effort.chars().take(32).collect::<String>(),
                    supported.join(", ")
                ),
            ),
            Self::MissingIdentity => (
                StatusCode::UNAUTHORIZED,
                "authentication_error",
                "missing_identity",
                None,
                "The request carries no caller identity.".to_owned(),
            ),
            Self::BudgetExhausted => (
                StatusCode::PAYMENT_REQUIRED,
                "insufficient_quota",
                "budget_exhausted",
                None,
                "The account's balance is spent. Add credit to continue.".to_owned(),
            ),
            Self::ProjectStopped(stop) => stopped_parts(*stop),
            Self::ProjectBusy { max } => (
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "project_too_many_in_flight",
                None,
                format!(
                    "The project already has {max} model calls in flight, the most it may run at once. Retry when one of them ends."
                ),
            ),
            Self::BudgetUnavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                "budget_unavailable",
                None,
                "The balance could not be determined right now. Retry shortly.".to_owned(),
            ),
            Self::RateLimited {
                model,
                scope,
                retry_after,
            } => (
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "rate_limit_exceeded",
                None,
                match scope {
                    LimitScope::Account => format!(
                        "You are over the rate limit of the model `{model}`. Retry in {retry_after} seconds."
                    ),
                    LimitScope::Total => format!(
                        "The model `{model}` is over its rate limit for all callers. Retry in {retry_after} seconds."
                    ),
                },
            ),
            Self::TooManyInFlight { max } => (
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "too_many_in_flight",
                None,
                format!(
                    "You already have {max} model calls in flight, the most one account may run at once. Retry when one of them ends."
                ),
            ),
            Self::ModelBusy { model, retry_after } => (
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "model_busy",
                None,
                format!(
                    "The model `{model}` is busy: all its slots are in use. Retry in {retry_after} seconds."
                ),
            ),
            Self::LimitUnavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                "rate_limit_unavailable",
                None,
                "The rate limit could not be checked right now. Retry shortly.".to_owned(),
            ),
            Self::OwnKeyUnavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                "own_key_unavailable",
                None,
                "Your own model key could not be used right now. Retry shortly.".to_owned(),
            ),
            Self::OwnKeyRefused => (
                StatusCode::FORBIDDEN,
                "permission_error",
                "own_key_refused",
                None,
                "The provider did not accept your key. Add your key again.".to_owned(),
            ),
            Self::OwnProviderLimited { .. } => (
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "provider_limited",
                None,
                "The provider says your key is over its limit. Retry later.".to_owned(),
            ),
            Self::OwnProviderUnavailable => (
                StatusCode::BAD_GATEWAY,
                "upstream_error",
                "provider_unavailable",
                None,
                "The model provider could not be reached.".to_owned(),
            ),
            Self::OwnKeyCapReached { name, .. } => (
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "own_key_cap_reached",
                None,
                format!("Your daily cap on your {name} key is reached. It resets at 00:00 UTC."),
            ),
            Self::OwnProviderRejected { status } => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "provider_rejected_request",
                None,
                format!("The provider rejected the request (HTTP {status})."),
            ),
            Self::OwnModelUnsupported => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "own_model_unsupported",
                Some("model"),
                "Your own models are served on the Responses, Chat Completions and Messages endpoints only."
                    .to_owned(),
            ),
            Self::Upstream(ProviderError::Timeout) => (
                StatusCode::GATEWAY_TIMEOUT,
                "upstream_error",
                "provider_timeout",
                None,
                "The model provider did not answer in time.".to_owned(),
            ),
            Self::Upstream(ProviderError::Unsupported(why)) => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "unsupported_for_model",
                None,
                format!("This model's provider cannot carry the request: {why}."),
            ),
            Self::Upstream(ProviderError::UpgradeRefused) => (
                StatusCode::BAD_GATEWAY,
                "upstream_error",
                "provider_upgrade_refused",
                None,
                "The model provider refused the WebSocket upgrade.".to_owned(),
            ),
            Self::Upstream(_) => (
                StatusCode::BAD_GATEWAY,
                "upstream_error",
                "provider_unavailable",
                None,
                "The model provider could not be reached.".to_owned(),
            ),
            Self::InvalidCompactionItem => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "invalid_compaction_item",
                Some("input"),
                "A `compaction` item of the input is not a compaction item this gateway made.".to_owned(),
            ),
            Self::CompactionItemUnsupported => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "compaction_item_unsupported",
                Some("input"),
                "The input holds a `compaction` item that this gateway did not make, and this model's provider cannot read one. Compact again through this gateway."
                    .to_owned(),
            ),
            Self::Signed(refusal) => signed_parts(*refusal),
            Self::ResponseStoreDisabled => (
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "response_store_disabled",
                None,
                "This gateway keeps no responses. Retrieve, delete and input items need a response store."
                    .to_owned(),
            ),
            Self::ResponseNotFound(id) => (
                StatusCode::NOT_FOUND,
                "invalid_request_error",
                "response_not_found",
                None,
                format!(
                    "No response found with id '{}'.",
                    id.chars().take(128).collect::<String>()
                ),
            ),
            Self::ResponseStoreUnavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                "response_store_unavailable",
                None,
                "The stored responses could not be read right now. Retry shortly.".to_owned(),
            ),
            Self::InvalidQuery { param, expected } => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "invalid_query_parameter",
                Some(param),
                format!("The query parameter `{param}` is not valid: expected {expected}."),
            ),
            Self::StreamNotSupported => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "stream_not_supported",
                Some("stream"),
                "Only a background response can be streamed after it was created.".to_owned(),
            ),
            Self::ContextUnavailable(id) => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "context_unavailable",
                None,
                format!(
                    "The response '{}' has no usage yet: it is still running, or it ended before the provider counted it. Ask for a completed response.",
                    id.chars().take(128).collect::<String>()
                ),
            ),
            Self::BackgroundRequiresStore => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "background_requires_store",
                Some("background"),
                "`background` needs a gateway that keeps responses. This gateway has no response store."
                    .to_owned(),
            ),
            Self::BackgroundCapacity => (
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "background_capacity",
                None,
                "This gateway replica is running as many background responses as it takes. Retry shortly."
                    .to_owned(),
            ),
            Self::NotBackground(id) => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "not_background",
                None,
                format!(
                    "The response '{}' was not created with `background: true`, so it cannot be cancelled.",
                    id.chars().take(128).collect::<String>()
                ),
            ),
            Self::ChatRefused { code, param, why } => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                code,
                Some(param.as_str()),
                format!("The request is not valid: {why}."),
            ),
            Self::NotImplemented(what) => (
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "not_implemented",
                None,
                format!("{what} is not implemented yet."),
            ),
        }
    }

    /// A low-cardinality word for `error.type`.
    #[must_use]
    pub fn code(&self) -> &'static str {
        self.parts().2
    }

    /// The `Retry-After` of a rate limit or of the in-flight cap, seconds.
    fn retry_after(&self) -> Option<HeaderValue> {
        match self {
            Self::RateLimited { retry_after, .. } => {
                HeaderValue::try_from(retry_after.to_string()).ok()
            }
            // A slot is free when a call ends, which nobody can foretell: a second is a polite first wait.
            Self::TooManyInFlight { .. } => Some(HeaderValue::from_static("1")),
            Self::OwnKeyUnavailable => Some(HeaderValue::from_static("5")),
            Self::OwnKeyCapReached { retry_after, .. } => {
                HeaderValue::try_from(retry_after.to_string()).ok()
            }
            Self::OwnProviderLimited {
                retry_after: Some(seconds),
            } => HeaderValue::try_from(seconds.to_string()).ok(),
            Self::ModelBusy { retry_after, .. } => {
                HeaderValue::try_from(retry_after.to_string()).ok()
            }
            // A busy reader or a busy budget frees up when a call ends.
            Self::File(crate::files::FileRefusal::Busy | crate::files::FileRefusal::BudgetBusy) => {
                Some(HeaderValue::from_static("1"))
            }
            _ => None,
        }
    }

    /// The status, for the request counter.
    #[must_use]
    pub fn status(&self) -> StatusCode {
        self.parts().0
    }
}

/// A project whose owner does not pay now: always a 402, so the caller waits and asks again later.
fn stopped_parts(
    stop: crate::budget::ProjectStop,
) -> (
    StatusCode,
    &'static str,
    &'static str,
    Option<&'static str>,
    String,
) {
    use crate::budget::ProjectStop;
    let (code, message) = match stop {
        ProjectStop::ProjectLimit => (
            "project_limit_reached",
            "The project's limit for this month is reached. Its owner can raise it.",
        ),
        ProjectStop::PersonLimit => (
            "project_person_limit_reached",
            "Your limit in this project for this month is reached. The project's owner can raise it.",
        ),
        ProjectStop::OwnerBalance => (
            "project_owner_exhausted",
            "The balance of the project's owner is spent. They can add credit or hand the project over.",
        ),
        ProjectStop::PledgeRequired => (
            "project_pledge_required",
            "The project's owner has to agree to pay for it, on their own device.",
        ),
    };
    (
        StatusCode::PAYMENT_REQUIRED,
        "insufficient_quota",
        code,
        None,
        message.to_owned(),
    )
}

/// The parts of a refusal of the signed-agent path. None is a 402: who pays is unknown, not out of money.
fn signed_parts(
    refusal: SignedRefusal,
) -> (
    StatusCode,
    &'static str,
    &'static str,
    Option<&'static str>,
    String,
) {
    let auth = |code, message: &str| {
        (
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            code,
            None,
            message.to_owned(),
        )
    };
    let denied = |code, message: &str| {
        (
            StatusCode::FORBIDDEN,
            "permission_error",
            code,
            None,
            message.to_owned(),
        )
    };
    match refusal {
        SignedRefusal::PromptRequired => auth(
            "prompt_signature_required",
            "A signed agent call carries the person's signed prompt in Prompt-User-Signature and Prompt-Binding.",
        ),
        SignedRefusal::PromptInvalid => denied(
            "prompt_signature_invalid",
            "The person's signed prompt was refused.",
        ),
        SignedRefusal::PromptExpired => denied(
            "prompt_expired",
            "The person's signed prompt is too old. It needs a new message from the person.",
        ),
        SignedRefusal::Signature => auth("signature_refused", "The request signature was refused."),
        SignedRefusal::RateLimited => (
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            "rate_limited",
            None,
            "The signing key is over its rate limit. Retry later.".to_owned(),
        ),
        SignedRefusal::TooLarge => (
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_request_error",
            "request_too_large",
            None,
            "The request body is over the limit.".to_owned(),
        ),
        SignedRefusal::UnsupportedMediaType => (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "invalid_request_error",
            "unsupported_media_type",
            None,
            "A signed body is application/vnd.another.cose+cbor-seq; v=1.".to_owned(),
        ),
        SignedRefusal::Unavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
            "signature_unavailable",
            None,
            "The signature could not be checked right now. Retry shortly.".to_owned(),
        ),
        SignedRefusal::ProjectRefused => denied(
            "project_refused",
            "The call does not count for this project: the person, the chat or the owner's statement was refused.",
        ),
        SignedRefusal::ProjectPledgeRequired => {
            stopped_parts(crate::budget::ProjectStop::PledgeRequired)
        }
        SignedRefusal::ProjectUnavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
            "project_unavailable",
            None,
            "The project could not be checked right now. Retry shortly.".to_owned(),
        ),
        SignedRefusal::NotAnAgent => denied(
            "agent_key_required",
            "Only an agent's key signs a call to the gateway directly.",
        ),
    }
}

/// Anthropic's error `type` for an HTTP status (Anthropic's errors page, *verified* 2026-12-03,
/// <https://platform.claude.com/docs/en/api/errors>: 400 `invalid_request_error`, 401 `authentication_error`, 402
/// `billing_error`, 403 `permission_error`, 404 `not_found_error`, 409 `conflict_error`, 413 `request_too_large`, 429
/// `rate_limit_error`, 500 `api_error`, 504 `timeout_error`, 529 `overloaded_error`). A status the page does not list
/// is `invalid_request_error` below 500 (the page: "The API might also use this error type for other 4XX status codes")
/// and `api_error` from 500.
#[must_use]
pub fn anthropic_type(status: StatusCode) -> &'static str {
    match status.as_u16() {
        401 => "authentication_error",
        402 => "billing_error",
        403 => "permission_error",
        404 => "not_found_error",
        409 => "conflict_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        504 => "timeout_error",
        529 => "overloaded_error",
        code if code < 500 => "invalid_request_error",
        _ => "api_error",
    }
}

/// Anthropic's error body. The gateway's own code goes in `error.details.error_code`, the place Anthropic's errors page
/// gives a code that names one cause of a `type` (*verified* 2026-12-03, same page, "Error codes").
#[must_use]
pub fn anthropic_body(status: StatusCode, message: &str, code: Option<&str>) -> serde_json::Value {
    let mut error = json!({"type": anthropic_type(status), "message": message});
    if let Some(code) = code {
        error["details"] = json!({"error_code": code});
    }
    json!({"type": "error", "error": error})
}

impl GatewayError {
    /// This refusal in Anthropic's shape, for the Messages front door. The status is the same as on the Responses
    /// front door (a spent balance is still a 402, an unreadable one a 503).
    #[must_use]
    pub fn into_anthropic_response(self) -> Response {
        let (status, _, code, _, message) = self.parts();
        let retry_after = self.retry_after();
        let refusal = self.refusal();
        let mut body = anthropic_body(status, &message, Some(code));
        if let (Some(extra), Some(details)) = (
            self.extra_fields(),
            body["error"]["details"].as_object_mut(),
        ) {
            details.extend(extra);
        }
        let mut response = (status, Json(body)).into_response();
        if let Some(value) = retry_after {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        response.extensions_mut().insert(refusal);
        response
    }
}

/// A refusal in structured form. It rides on the response beside its JSON body (as an extension, never a header), so the
/// signed-agent path, which never answers JSON, can write it in the compact form without reading the body back
/// ([`crate::signed_refusal`]).
#[derive(Clone, Debug)]
pub struct Refusal {
    /// The status of the response.
    pub status: StatusCode,
    /// The gateway's own code (`prompt_expired`, `budget_exhausted`, ...).
    pub code: String,
    /// The fixed message the JSON body carries.
    pub message: String,
    /// The class of the stream's error item (`adam-llm-stream`) for a caller that asked for the stream.
    pub class: ErrorClass,
    /// Whether a retry may work: a rate limit, the shed, an upstream that did not answer.
    pub retryable: bool,
}

impl GatewayError {
    /// This refusal in structured form.
    #[must_use]
    pub fn refusal(&self) -> Refusal {
        let (status, _, code, _, message) = self.parts();
        let class = match self {
            Self::Upstream(ProviderError::Timeout) => ErrorClass::Silent,
            Self::Upstream(ProviderError::Interrupted) => ErrorClass::Closed,
            Self::Upstream(ProviderError::Unreachable | ProviderError::UpgradeRefused) => {
                ErrorClass::Provider
            }
            _ => ErrorClass::Gateway,
        };
        Refusal {
            status,
            code: code.to_owned(),
            message,
            class,
            retryable: matches!(status.as_u16(), 429 | 502 | 503 | 504),
        }
    }
}

impl GatewayError {
    /// This refusal as an `error` event of the Responses WebSocket mode (ADR-AG-0002): the same status, type, code,
    /// param and message as the HTTP body it would have been.
    #[must_use]
    pub fn ws_event(&self) -> serde_json::Value {
        let (status, kind, code, param, message) = self.parts();
        crate::responses_ws::error_event(status.as_u16(), kind, code, &message, param)
    }
}

impl GatewayError {
    /// OpenAI's error body for this refusal: `{"error": {message, type, param, code}}`. The Chat Completions front door
    /// also writes it as the error of a stream that fails after it began.
    #[must_use]
    pub fn openai_body(&self) -> serde_json::Value {
        let (_, kind, code, param, message) = self.parts();
        let mut body =
            json!({"error": {"message": message, "type": kind, "param": param, "code": code}});
        if let (Some(extra), Some(error)) = (self.extra_fields(), body["error"].as_object_mut()) {
            error.extend(extra);
        }
        body
    }

    /// The fields beyond the four that a refusal's `error` object holds: the cap of a person's own key names its provider and
    /// the time it resets (the golden files `call-429-own_key_cap_reached` state it).
    fn extra_fields(&self) -> Option<serde_json::Map<String, serde_json::Value>> {
        match self {
            Self::OwnKeyCapReached {
                provider,
                resets_at,
                ..
            } => {
                let mut extra = serde_json::Map::new();
                extra.insert("provider".to_owned(), json!(provider));
                extra.insert("resetsAt".to_owned(), json!(resets_at));
                Some(extra)
            }
            _ => None,
        }
    }
}

impl IntoResponse for GatewayError {
    fn into_response(self) -> Response {
        let (status, ..) = self.parts();
        let retry_after = self.retry_after();
        let body = self.openai_body();
        let refusal = self.refusal();
        let mut response = (status, Json(body)).into_response();
        if let Some(value) = retry_after {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        response.extensions_mut().insert(refusal);
        response
    }
}

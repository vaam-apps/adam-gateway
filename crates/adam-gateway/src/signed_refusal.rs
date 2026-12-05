//! A refusal on the signed-agent path is never JSON ([`crate::signed_agents`]).
//!
//! A caller that signs its call is on the signed wire (`application/vnd.another.cose+cbor-seq; v=1`, a `Request-Signature`
//! or a `Stream-Header`). Whatever refuses it, a refusal of the signed path itself (401, 403, 413, 415, 429, 503), of the
//! budget (402, 503), of a rate limit (429), of the request (400, 404), of the router (404, 405, 413) or the provider's own
//! error before any answer began, is written in one of two forms, chosen by the caller's `Accept`:
//!
//! | `Accept` | The refusal |
//! |---|---|
//! | names `application/cbor-seq` (the model's stream, `adam-llm-stream`, `Another-Stream: llm/1`) | the stream's own error item `[5, {class, retryable, message}]` and nothing else. The status stays. The stream's decoder reads it as it reads a stream that failed after its head, so a caller of the stream handles one error path. The item has no code, so the gateway's code is the response header `Error-Code` |
//! | anything else, or none | the signed wire's answer form: item 0 (`AnswerConfig::named(Kind::Bytes)`), then CrateStack's RPC error `{code, message, details: {error_code}}` in CBOR, with `Content-Type: application/vnd.another.cose+cbor-seq; v=1` |
//!
//! `code` is CrateStack's (`invalid_argument`, `unauthenticated`, `permission_denied`, `not_found`, `resource_exhausted`,
//! `unavailable`, `internal`), by status. `error_code` is the gateway's own (`prompt_expired`, `budget_exhausted`, ...), the
//! word the JSON body carried as `error.code`; a provider's own code (`error.code` of its body) when the provider refused.
//! `message` is the gateway's fixed text, or the provider's, cut at 1,024 bytes. The status and `Retry-After` stay.
//!
//! A response that is already a stream (the compact stream that failed after its head, which ends with its own error item,
//! or SSE) is not touched: its status is the one the head had. A request on the edge path is not touched either: the edge
//! decides its form.

use adam_cose_stream::{AnswerConfig, Kind, MediaType, encode_answer_head};
use adam_llm_stream::{ErrorClass, Item, MEDIA_TYPE, VERSION, VERSION_HEADER, encode};
use axum::body::{Body, to_bytes};
use axum::http::header::{CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, TRANSFER_ENCODING};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use ciborium::Value;

use crate::error::Refusal;

/// The most of a provider's error body that is read (the gateway buffered it whole already).
const MAX_READ: usize = 64 << 10;
/// The longest message passed on, in bytes.
const MAX_MESSAGE: usize = 1024;
/// The header that carries the gateway's code on the stream's form, which has no field for it.
pub const ERROR_CODE: &str = "error-code";

/// CrateStack's RPC code for a status. A spent balance (402) and a rate limit (429) are both `resource_exhausted`:
/// `error_code` tells them apart.
#[must_use]
pub fn rpc_code(status: StatusCode) -> &'static str {
    match status.as_u16() {
        401 => "unauthenticated",
        403 => "permission_denied",
        404 => "not_found",
        409 => "conflict",
        402 | 429 => "resource_exhausted",
        501..=504 | 529 => "unavailable",
        400..=499 => "invalid_argument",
        _ => "internal",
    }
}

/// The text and the gateway code of a refusal nobody wrote through [`crate::error::GatewayError`]: the router's, or a
/// provider's that was passed on.
fn framework(status: StatusCode) -> (&'static str, &'static str) {
    match status.as_u16() {
        404 => ("not_found", "No such route."),
        405 => (
            "method_not_allowed",
            "The method is not allowed on this route.",
        ),
        413 => ("request_too_large", "The request body is over the limit."),
        415 => ("unsupported_media_type", "The media type is not supported."),
        _ => ("provider_error", "The model provider refused the call."),
    }
}

/// Keep a code that is a plain word: letters, digits, `_`, `.` and `-`, at most 64.
fn word(code: &str) -> Option<String> {
    (!code.is_empty()
        && code.len() <= 64
        && code
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')))
    .then(|| code.to_owned())
}

/// `message`, cut at [`MAX_MESSAGE`] bytes on a character boundary.
fn cut(message: &str) -> String {
    let mut end = message.len().min(MAX_MESSAGE);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    message[..end].to_owned()
}

/// What a provider's error body said, in OpenAI's shape (`{"error": {"message", "code"}}`, which every adapter renders) or
/// Anthropic's (`{"type": "error", "error": {"message", "details": {"error_code"}}}`).
fn said(body: &[u8]) -> (Option<String>, Option<String>) {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return (None, None);
    };
    let Some(error) = value.get("error") else {
        return (None, None);
    };
    let text = |v: Option<&serde_json::Value>| v.and_then(|v| v.as_str()).map(str::to_owned);
    let code = text(error.get("code"))
        .or_else(|| text(error.get("details").and_then(|d| d.get("error_code"))))
        .and_then(|c| word(&c));
    (code, text(error.get("message")).map(|m| cut(&m)))
}

/// The refusal of a response nobody made through [`crate::error::GatewayError`].
async fn read(status: StatusCode, body: Body) -> Refusal {
    let (code, message) = framework(status);
    let (said_code, said_message) = match to_bytes(body, MAX_READ).await {
        Ok(bytes) => said(&bytes),
        Err(_) => (None, None),
    };
    // a router's refusal has no body worth reading; a provider's body names its own code and message
    let provider = code == "provider_error";
    Refusal {
        status,
        code: match said_code {
            Some(code) if provider => code,
            _ => code.to_owned(),
        },
        message: if provider {
            said_message.unwrap_or_else(|| message.to_owned())
        } else {
            message.to_owned()
        },
        class: if provider {
            ErrorClass::Provider
        } else {
            ErrorClass::Gateway
        },
        retryable: matches!(status.as_u16(), 429 | 502 | 503 | 504),
    }
}

/// The compact form of `refusal`: item 0, then `{code, message, details: {error_code}}`.
fn compact(refusal: &Refusal) -> Vec<u8> {
    let mut out = encode_answer_head(&AnswerConfig::named(Kind::Bytes));
    let text = |s: &str| Value::Text(s.to_owned());
    let item = Value::Map(vec![
        (text("code"), text(rpc_code(refusal.status))),
        (text("message"), text(&refusal.message)),
        (
            text("details"),
            Value::Map(vec![(text("error_code"), text(&refusal.code))]),
        ),
    ]);
    // a map of text values always encodes
    let _ = ciborium::ser::into_writer(&item, &mut out);
    out
}

/// Write `response` as the signed path writes a refusal, when it is one. `stream` is whether the caller's `Accept` names the
/// model's stream. A response that is not an error, or is already a stream, passes as it came.
pub(crate) async fn write(response: Response, stream: bool) -> Response {
    let status = response.status();
    if !(status.is_client_error() || status.is_server_error()) {
        return response;
    }
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|t| {
            t.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        });
    if matches!(
        content_type.as_deref(),
        Some("application/cbor-seq" | "text/event-stream")
    ) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let refusal = match parts.extensions.remove::<Refusal>() {
        Some(refusal) => refusal,
        None => read(status, body).await,
    };
    for name in [
        CONTENT_TYPE,
        CONTENT_LENGTH,
        CONTENT_ENCODING,
        TRANSFER_ENCODING,
    ] {
        parts.headers.remove(name);
    }
    let body = if stream {
        parts
            .headers
            .insert(CONTENT_TYPE, HeaderValue::from_static(MEDIA_TYPE));
        parts.headers.insert(
            HeaderName::from_static(VERSION_HEADER),
            HeaderValue::from_static(VERSION),
        );
        if let Ok(code) = HeaderValue::from_str(&refusal.code) {
            parts
                .headers
                .insert(HeaderName::from_static(ERROR_CODE), code);
        }
        let mut out = Vec::new();
        encode(
            &Item::Error {
                class: refusal.class,
                retryable: refusal.retryable,
                message: refusal.message.clone(),
            },
            &mut out,
        );
        out
    } else {
        parts.headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_str(&MediaType.to_string())
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
        );
        compact(&refusal)
    };
    Response::from_parts(parts, Body::from(body))
}

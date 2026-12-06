//! What the gateway does with a provider's own error answer (HTTP 4xx and 5xx): it logs the status and a short reason, tells a
//! model that wrote an unusable tool call apart from an outage, and never forwards a long body.
//!
//! The log gets the status, a fixed sentence, the body's length and the provider's error message cut to
//! [`LOG_MESSAGE_MAX_CHARS`] characters (so one refusal can be told from another; it can quote a field of the request, so it
//! is short and cleaned). A caller of a body over [`BODY_PASS_MAX_BYTES`] gets the provider's `error.message`, cleaned and cut to
//! [`REASON_MAX_CHARS`] characters. No request body, header or key is read here.

use axum::http::StatusCode;
use bytes::Bytes;
use serde_json::{Value, json};

/// The longest reason that is logged or sent to a caller, in characters.
pub const REASON_MAX_CHARS: usize = 300;

/// The longest provider message that is logged, in characters.
pub const LOG_MESSAGE_MAX_CHARS: usize = 200;

/// A provider's error body above this size is replaced by a short one. A smaller one is passed as it came.
pub const BODY_PASS_MAX_BYTES: usize = 4096;

/// The stable `error.code` of a model that wrote a tool call whose arguments are not valid JSON.
pub const MODEL_OUTPUT_INVALID: &str = "model_output_invalid";

/// What to do with the provider's answer.
#[derive(Debug, PartialEq, Eq)]
pub struct Verdict {
    /// The status for the caller.
    pub status: StatusCode,
    /// The body for the caller, when it is not the provider's.
    pub body: Option<Bytes>,
    /// Why, for the log: a fixed sentence. Never the provider's text, which can quote the prompt or the model's output.
    pub reason: &'static str,
    /// The provider's body length in bytes, for the log.
    pub body_len: usize,
    /// The provider's `error.message`, cleaned and cut to [`LOG_MESSAGE_MAX_CHARS`] characters, for the log: what the provider
    /// says it refused. It can quote a field of the request, so it is cut short.
    pub message: String,
    /// The stable code of the refusal, when the gateway knows it.
    pub code: Option<&'static str>,
}

/// The provider's reason: `error.message`, else the body as text, cleaned and cut.
#[must_use]
pub fn reason_of(body: &[u8]) -> String {
    let text = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|json| {
            json.pointer("/error/message")
                .or_else(|| json.get("message"))
                .or_else(|| json.get("error"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| String::from_utf8_lossy(body).into_owned());
    clean(&text)
}

/// Control characters become spaces, a word of [`LONGEST_WORD`] characters or more (a key, a token, an id) is cut out, and
/// the result is at most [`REASON_MAX_CHARS`] characters.
fn clean(text: &str) -> String {
    let spaced: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut out = String::new();
    for (index, word) in spaced.split(' ').enumerate() {
        if index > 0 {
            out.push(' ');
        }
        if word.chars().count() >= LONGEST_WORD {
            out.push_str("[cut]");
        } else {
            out.push_str(word);
        }
    }
    out.chars().take(REASON_MAX_CHARS).collect()
}

/// The message as the log gets it.
///
/// A word with a digit, an `@`, a `:` or a `/` in it (a token, an id, a phone number, an address, a URL) is replaced by `[cut]`.
fn log_message(message: &str) -> String {
    let safe: Vec<&str> = message
        .split(' ')
        .map(|word| {
            if word
                .chars()
                .any(|c| c.is_ascii_digit() || matches!(c, '@' | ':' | '/'))
            {
                "[cut]"
            } else {
                word
            }
        })
        .collect();
    safe.join(" ").chars().take(LOG_MESSAGE_MAX_CHARS).collect()
}

/// A word this long is not prose.
const LONGEST_WORD: usize = 24;

/// A llama.cpp-style refusal because the model's tool-call arguments did not parse (`Failed to parse tool call arguments as
/// JSON`). Matched loosely on the message so a neighbouring server's wording also counts.
#[must_use]
pub fn is_invalid_tool_arguments(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    (lower.contains("tool call arguments") && (lower.contains("json") || lower.contains("parse")))
        || lower.contains("failed to parse tool call")
}

/// Decides for a provider's error answer. `None` for a success.
#[must_use]
pub fn judge(status: u16, body: &[u8]) -> Option<Verdict> {
    if status < 400 {
        return None;
    }
    let body_len = body.len();
    let passed = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    let message = reason_of(body);
    if is_invalid_tool_arguments(&message) {
        let text = "The model wrote a tool call whose arguments are not valid JSON. Sending the same request again is likely to fail the same way.";
        let body = json!({"error": {
            "message": text,
            "type": "model_output_error",
            "param": null,
            "code": MODEL_OUTPUT_INVALID,
            "retryable": false,
        }});
        return Some(Verdict {
            // 4xx on purpose: callers retry a 5xx, and a plain resend does not cure this.
            status: StatusCode::UNPROCESSABLE_ENTITY,
            body: Some(Bytes::from(body.to_string())),
            reason: "the model's tool-call arguments are not valid JSON",
            body_len,
            message: log_message(&message),
            code: Some(MODEL_OUTPUT_INVALID),
        });
    }
    let replaced = (body.len() > BODY_PASS_MAX_BYTES).then(|| {
        let kind = if passed.is_server_error() {
            "upstream_error"
        } else {
            "invalid_request_error"
        };
        Bytes::from(
            json!({"error": {
                "message": format!("The model provider refused the call (HTTP {status}): {message}"),
                "type": kind,
                "param": null,
                "code": "provider_refused",
            }})
            .to_string(),
        )
    });
    Some(Verdict {
        status: passed,
        body: replaced,
        reason: "the provider refused the call",
        body_len,
        message: log_message(&message),
        code: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_gets_the_providers_message_cut_short() {
        let body = br#"{"error":{"message":"The reasoning_content in the thinking mode must be passed back to the API."}}"#;
        let verdict = judge(400, body).unwrap();
        assert_eq!(
            verdict.message,
            "The reasoning_content in the thinking mode must be passed back to the API."
        );
        let body =
            br#"{"error":{"message":"bad field for a@b.cd call +237612345678 on https://x.y ok"}}"#;
        assert_eq!(
            judge(400, body).unwrap().message,
            "bad field for [cut] call [cut] on [cut] ok"
        );
        let long = format!(r#"{{"error":{{"message":"{}"}}}}"#, "word ".repeat(100));
        assert_eq!(
            judge(400, long.as_bytes()).unwrap().message.chars().count(),
            LOG_MESSAGE_MAX_CHARS
        );
    }

    const LLAMA: &str = r#"{"error":{"code":500,"message":"Failed to parse tool call arguments as JSON: [json.exception.parse_error.101] parse error at line 3, column 23461: syntax error while parsing value - invalid string: missing closing quote; last read: '\"Quick question'","type":"server_error"}}"#;

    #[test]
    fn a_success_is_not_judged() {
        assert_eq!(judge(200, b"{}"), None);
    }

    #[test]
    fn invalid_tool_arguments_become_a_non_retryable_422_with_a_fixed_reason() {
        let verdict = judge(500, LLAMA.as_bytes()).unwrap();
        assert_eq!(verdict.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(verdict.code, Some(MODEL_OUTPUT_INVALID));
        assert!(!verdict.reason.contains("Quick"), "the quote is not logged");
        assert_eq!(verdict.body_len, LLAMA.len());
        let body: Value = serde_json::from_slice(&verdict.body.unwrap()).unwrap();
        assert_eq!(body["error"]["code"], MODEL_OUTPUT_INVALID);
        assert_eq!(body["error"]["retryable"], false);
        assert!(!body.to_string().contains("Quick"));
    }

    #[test]
    fn another_failure_keeps_its_status_and_a_short_body() {
        let body = br#"{"error":{"message":"slot unavailable"}}"#;
        let verdict = judge(503, body).unwrap();
        assert_eq!(verdict.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(verdict.body, None);
        assert_eq!(reason_of(body), "slot unavailable");
        assert!(!verdict.reason.contains("slot"));
    }

    #[test]
    fn a_long_body_is_replaced_and_the_reason_is_cut() {
        let long = format!(r#"{{"error":{{"message":"{}"}}}}"#, "word ".repeat(4_600));
        let verdict = judge(500, long.as_bytes()).unwrap();
        assert_eq!(verdict.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(verdict.body_len, long.len());
        let sent = verdict.body.unwrap();
        assert!(sent.len() < 1024);
        assert!(String::from_utf8_lossy(&sent).contains("word word"));
        let body: Value = serde_json::from_slice(&sent).unwrap();
        assert_eq!(body["error"]["code"], "provider_refused");
    }

    #[test]
    fn control_characters_never_reach_a_log_line() {
        assert_eq!(reason_of(b"a\nb\x1b[31mc"), "a b [31mc");
        assert_eq!(
            reason_of(b"Incorrect API key provided: sk-abcdefghijklmnopqrstuvwxyz0123"),
            "Incorrect API key provided: [cut]"
        );
    }
}

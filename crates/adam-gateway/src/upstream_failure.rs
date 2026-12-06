//! What the gateway does with a provider's own error answer (HTTP 4xx and 5xx): it logs why the provider refused, tells a
//! model that wrote an unusable tool call apart from an outage, and never forwards a long body.
//!
//! The log of it has three levels, all under the one target [`LOG_TARGET`], so an operator turns the detail up for a diagnosis
//! with `RUST_LOG=info,adam_gateway::upstream=debug` (or `trace`) and down again after:
//!
//! - **WARN, always on:** the provider, the status, a fixed sentence, the body's length, the provider's error message cut to
//!   [`LOG_MESSAGE_MAX_CHARS`] characters with every word holding a digit, `@`, `:` or `/` cut (`provider_message`, so one
//!   refusal can be told from another; a reviewed trade the owner asked for, 2026-12-06), and three identifiers from the body's
//!   `error` object, `type`, `code` and `param` (`error_type`, `error_code`, `error_param`). An identifier is kept only when it
//!   is a string of at most [`IDENT_MAX_CHARS`] ASCII letters, digits, `_`, `-`, `.`, `[` and `]` (a numeric `code` is kept as
//!   its decimal text); anything else, such as a sentence, is dropped. That alphabet has no space and no quote, so a value that
//!   passes is a name, not a quotation of the prompt or of the model's output. Beyond `provider_message`, the provider's text is not logged at this level.
//! - **DEBUG, off by default:** the provider's reason (`provider_reason`), [`reason_of`]: `error.message`, control characters
//!   turned to spaces, words of [`LONGEST_WORD`] characters or more cut out, at most [`REASON_MAX_CHARS`] characters. It is the
//!   text a caller of a large body already gets. It can still quote the prompt or what the model wrote.
//! - **TRACE, off by default:** the body as received (`provider_body`): lossy UTF-8, control characters turned to spaces, cut
//!   to [`BODY_PASS_MAX_BYTES`] bytes. It can quote the prompt or the model's output.
//!
//! DEBUG and TRACE are built only when the level is enabled. No request body, header or key is read here. A caller of a body over
//! [`BODY_PASS_MAX_BYTES`] gets the provider's `error.message`, cleaned and cut to [`REASON_MAX_CHARS`] characters.

use axum::http::StatusCode;
use bytes::Bytes;
use serde_json::{Value, json};

/// The longest reason that is logged or sent to a caller, in characters.
pub const REASON_MAX_CHARS: usize = 300;

/// The target of the three log events of a provider's error answer (see the module docs).
pub const LOG_TARGET: &str = "adam_gateway::upstream";

/// The longest identifier kept for the log, in characters.
pub const IDENT_MAX_CHARS: usize = 64;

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
    /// The provider's `error.type`, when it is an identifier (see [`identifier`]). For the log.
    pub error_type: Option<String>,
    /// The provider's `error.code`, when it is an identifier or a number. For the log.
    pub error_code: Option<String>,
    /// The provider's `error.param`, when it is an identifier. For the log.
    pub error_param: Option<String>,
}

/// The value as a log identifier: a string of 1 to [`IDENT_MAX_CHARS`] ASCII letters, digits, `_`, `-`, `.`, `[` and `]`,
/// or a number as its decimal text. Anything else is `None`: prose can quote the prompt, an identifier cannot.
#[must_use]
pub fn identifier(value: &Value) -> Option<String> {
    let text = match value {
        Value::String(s) => s.clone(),
        Value::Number(n) if n.is_i64() || n.is_u64() => n.to_string(),
        _ => return None,
    };
    let fits = !text.is_empty()
        && text.len() <= IDENT_MAX_CHARS
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'[' | b']'));
    fits.then_some(text)
}

/// The body as text for the TRACE log: lossy UTF-8, control characters turned to spaces, cut to [`BODY_PASS_MAX_BYTES`] bytes
/// on a character boundary.
#[must_use]
pub fn body_text(body: &[u8]) -> String {
    let mut out = String::new();
    for c in String::from_utf8_lossy(body).chars() {
        let c = if c.is_control() { ' ' } else { c };
        if out.len() + c.len_utf8() > BODY_PASS_MAX_BYTES {
            break;
        }
        out.push(c);
    }
    out
}

/// Logs a provider's error answer at the three levels (see the module docs). `body` is what [`judge`] judged.
pub fn log(provider: &str, upstream_status: u16, verdict: &Verdict, body: &[u8]) {
    tracing::warn!(
        target: LOG_TARGET,
        provider = provider,
        upstream_status = upstream_status,
        reason = verdict.code.unwrap_or("provider_refused"),
        body_bytes = verdict.body_len,
        error_type = verdict.error_type.as_deref().unwrap_or(""),
        error_code = verdict.error_code.as_deref().unwrap_or(""),
        error_param = verdict.error_param.as_deref().unwrap_or(""),
        provider_message = %verdict.message,
        "{}",
        verdict.reason
    );
    if tracing::enabled!(target: LOG_TARGET, tracing::Level::DEBUG) {
        tracing::debug!(
            target: LOG_TARGET,
            provider = provider,
            upstream_status = upstream_status,
            provider_reason = %reason_of(body),
            "the provider's reason"
        );
    }
    if tracing::enabled!(target: LOG_TARGET, tracing::Level::TRACE) {
        tracing::trace!(
            target: LOG_TARGET,
            provider = provider,
            upstream_status = upstream_status,
            provider_body = %body_text(body),
            "the provider's body"
        );
    }
}

/// `(type, code, param)` of the body's `error` object, each kept only as an identifier. A body that is not JSON gives none.
fn error_identifiers(body: &[u8]) -> (Option<String>, Option<String>, Option<String>) {
    let Ok(json) = serde_json::from_slice::<Value>(body) else {
        return (None, None, None);
    };
    let field = |name: &str| json.pointer(&format!("/error/{name}")).and_then(identifier);
    (field("type"), field("code"), field("param"))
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
    let (error_type, error_code, error_param) = error_identifiers(body);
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
            error_type,
            error_code,
            error_param,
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
        error_type,
        error_code,
        error_param,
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
    fn a_deepinfra_400_gives_its_type_param_and_code() {
        let body = br#"{"error":{"message":"Invalid value for the secret prompt text","type":"invalid_request_error","param":"messages[0].role","code":"invalid_value"}}"#;
        let verdict = judge(400, body).unwrap();
        assert_eq!(verdict.error_type.as_deref(), Some("invalid_request_error"));
        assert_eq!(verdict.error_code.as_deref(), Some("invalid_value"));
        assert_eq!(verdict.error_param.as_deref(), Some("messages[0].role"));
    }

    #[test]
    fn a_number_code_is_kept_as_text_and_what_the_adapters_produce_is_read() {
        let verdict = judge(500, LLAMA.as_bytes()).unwrap();
        assert_eq!(verdict.error_code.as_deref(), Some("500"));
        assert_eq!(verdict.error_type.as_deref(), Some("server_error"));
        assert_eq!(verdict.error_param, None);
        // What the DeepInfra adapter makes of a FastAPI-style `detail` (chat::detail_error).
        let detail = br#"{"detail":[{"loc":["body","messages",0,"role"],"msg":"Input should be 'system'","type":"literal_error"}]}"#;
        let adapted =
            crate::chat::detail_error(422, &serde_json::from_slice(detail).unwrap()).unwrap();
        let verdict = judge(422, adapted.to_string().as_bytes()).unwrap();
        assert_eq!(verdict.error_type.as_deref(), Some("invalid_request_error"));
        assert_eq!(verdict.error_param.as_deref(), Some("role"));
        assert_eq!(verdict.error_code, None);
    }

    #[test]
    fn a_value_that_is_prose_or_too_long_is_dropped() {
        let long = "a".repeat(IDENT_MAX_CHARS + 1);
        let body = format!(
            r#"{{"error":{{"message":"m","type":"{long}","param":"the user said hello","code":"it's \"quoted\""}}}}"#
        );
        let verdict = judge(400, body.as_bytes()).unwrap();
        assert_eq!(verdict.error_type, None);
        assert_eq!(verdict.error_param, None);
        assert_eq!(verdict.error_code, None);
        let exact = "a".repeat(IDENT_MAX_CHARS);
        assert_eq!(identifier(&json!(exact)), Some(exact));
        assert_eq!(identifier(&json!("")), None);
        assert_eq!(identifier(&json!(["x"])), None);
        assert_eq!(identifier(&json!(1.5)), None);
        assert_eq!(identifier(&json!(null)), None);
    }

    #[test]
    fn the_message_is_never_in_what_is_logged() {
        let body = br#"{"error":{"message":"SECRETPROMPT","type":"t","param":"p","code":"c"}}"#;
        let verdict = judge(400, body).unwrap();
        let logged = format!(
            "{} {:?} {:?} {:?} {:?}",
            verdict.reason,
            verdict.code,
            verdict.error_type,
            verdict.error_code,
            verdict.error_param
        );
        assert!(!logged.contains("SECRETPROMPT"));
        // A message put into an identifier field is dropped too, not logged.
        let sneaky = br#"{"error":{"message":"x","type":"SECRETPROMPT quote","code":"a b"}}"#;
        let verdict = judge(400, sneaky).unwrap();
        assert_eq!((verdict.error_type, verdict.error_code), (None, None));
    }

    #[test]
    fn a_body_that_is_not_json_gives_no_identifier() {
        for body in [
            &b"<html>bad gateway</html>"[..],
            b"",
            b"[1,2]",
            b"{\"error\":\"text\"}",
        ] {
            let verdict = judge(502, body).unwrap();
            assert_eq!(
                (verdict.error_type, verdict.error_code, verdict.error_param),
                (None, None, None)
            );
        }
    }

    #[test]
    fn control_characters_never_reach_a_log_line() {
        assert_eq!(reason_of(b"a\nb\x1b[31mc"), "a b [31mc");
        assert_eq!(
            reason_of(b"Incorrect API key provided: sk-abcdefghijklmnopqrstuvwxyz0123"),
            "Incorrect API key provided: [cut]"
        );
    }

    /// What `log` wrote under the filter `directives`, as JSON lines.
    fn logged(directives: &str, status: u16, body: &[u8]) -> String {
        // The writer is synchronous, so it sends on an unbounded channel, whose `send` never waits (ADR-0056).
        #[derive(Clone)]
        struct Sink(tokio::sync::mpsc::UnboundedSender<Vec<u8>>);
        impl std::io::Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                let _ = self.0.send(bytes.to_vec());
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
        let writer = Sink(sender);
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_env_filter(directives)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let verdict = judge(status, body).unwrap();
            log("deepinfra", status, &verdict, body);
        });
        let mut bytes = Vec::new();
        while let Ok(chunk) = received.try_recv() {
            bytes.extend(chunk);
        }
        String::from_utf8(bytes).unwrap()
    }

    const REFUSED: &[u8] = br#"{"error":{"message":"SECRETREASON about the prompt","type":"invalid_request_error","param":"messages","code":"bad"},"echo":"SECRETBODY"}"#;

    #[test]
    fn warn_logs_the_identifiers_and_the_short_message_but_neither_the_reason_nor_the_body() {
        let out = logged("info", 400, REFUSED);
        assert_eq!(out.lines().count(), 1, "{out}");
        assert!(
            out.contains(r#""error_type":"invalid_request_error""#),
            "{out}"
        );
        assert!(
            out.contains(r#""error_code":"bad""#) && out.contains(r#""error_param":"messages""#)
        );
        // The short, cleaned message is at WARN (`provider_message`); the reason and the body fields are not.
        assert!(out.contains(r#""provider_message":""#), "{out}");
        assert!(!out.contains("SECRETBODY"), "{out}");
        assert!(!out.contains("provider_reason") && !out.contains("provider_body"));
        // The other target's DEBUG does not turn the reason on.
        let out = logged("info,adam_gateway=info", 400, REFUSED);
        assert!(!out.contains("provider_reason"), "{out}");
    }

    #[test]
    fn debug_logs_the_reason_and_not_the_body() {
        let out = logged("info,adam_gateway::upstream=debug", 400, REFUSED);
        assert_eq!(out.lines().count(), 2, "{out}");
        assert!(out.contains("SECRETREASON about the prompt"), "{out}");
        assert!(
            !out.contains("SECRETBODY") && !out.contains("provider_body"),
            "{out}"
        );
    }

    #[test]
    fn trace_logs_the_reason_and_the_body() {
        let out = logged("info,adam_gateway::upstream=trace", 400, REFUSED);
        assert_eq!(out.lines().count(), 3, "{out}");
        assert!(
            out.contains("SECRETREASON") && out.contains("SECRETBODY"),
            "{out}"
        );
        assert!(out.contains("provider_reason") && out.contains("provider_body"));
    }

    #[test]
    fn the_body_text_is_cleaned_and_cut_on_a_character_boundary() {
        assert_eq!(body_text(b"a\nb\x1bc"), "a b c");
        let wide = "é".repeat(BODY_PASS_MAX_BYTES);
        let cut = body_text(wide.as_bytes());
        assert_eq!(cut.len(), BODY_PASS_MAX_BYTES);
        assert_eq!(body_text(&[0xff, b'x']), "\u{fffd}x");
    }
}

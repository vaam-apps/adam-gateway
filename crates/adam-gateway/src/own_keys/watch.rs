//! What may leave a call on a person's own key, and what the call used.
//!
//! The provider's words never reach the caller, the log or the response store: an error it sends inside a success (a `200` with an
//! error body, a `response.failed`, an `error` event) is replaced by one fixed sentence, whole events at a time. Whatever the wire,
//! the answer that reaches this module is the gateway's Responses rendering, so one reader serves all seven providers.
//!
//! The same read counts the call: the text streamed, and the provider's usage, read strictly. A usage that is zero, negative or too
//! large to be a count is no count ([`Strict`]), and the call is counted by its estimate.
//!
//! [`Watched`] wraps a streamed answer. It settles the call at the answer's last event (not when the connection is dropped), when the
//! stream breaks, and when the caller leaves, with what has been seen by then.

use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_util::Stream;
use futures_util::stream::BoxStream;
use serde_json::{Value, json};

use super::call::{IMAGE_TOKENS, Outcome, OwnCall};
use crate::event::{Chunk, Event};
use crate::provider::ProviderError;
use crate::tokens::Usage;

/// The one sentence an error of the provider's becomes.
pub const PROVIDER_ERROR: &str = "The model provider reported an error.";

/// The most a count of tokens may be and still be read as one (the same bound as the platform's usage reader).
const MAX_TOKENS: u64 = 10_000_000;
/// The most of an event that is held while its end is waited for. Past it the event is dropped: it is not the provider's to send.
const MAX_EVENT: usize = 8 << 20;
/// The most of one event that is held when the stream is assembled into one answer (an unstreamed call's): the final event holds the
/// whole answer.
pub const MAX_ASSEMBLED_EVENT: usize = 64 << 20;

/// What a `usage` object says, read strictly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strict {
    /// A count: the larger of the total and the input plus the output.
    Counted(u64),
    /// Zero, negative, too large, not a number, or no count at all: no count.
    Unreadable,
}

fn field(usage: &Value, name: &str) -> Result<Option<u64>, ()> {
    match usage.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .filter(|n| *n <= MAX_TOKENS)
            .map(Some)
            .ok_or(()),
    }
}

/// Read a Responses `usage` object strictly.
#[must_use]
pub fn strict(usage: &Value) -> Strict {
    let (Ok(input), Ok(output), Ok(total)) = (
        field(usage, "input_tokens"),
        field(usage, "output_tokens"),
        field(usage, "total_tokens"),
    ) else {
        return Strict::Unreadable;
    };
    if input.is_none() && output.is_none() {
        return Strict::Unreadable;
    }
    let counted = total
        .unwrap_or(0)
        .max(input.unwrap_or(0) + output.unwrap_or(0));
    if counted == 0 {
        Strict::Unreadable
    } else {
        Strict::Counted(counted)
    }
}

/// What the gateway has seen of one answer.
#[derive(Clone, Debug, Default)]
pub struct Observed {
    /// The bytes of every `….delta` event the caller got (text, reasoning, refusal, arguments, a kind nobody here knows yet).
    deltas: u64,
    /// The bytes the gateway holds back and does not send as they come (a tool call's arguments), not yet sent whole.
    held: u64,
    /// The bytes of what every kind of `….done` event and of a whole body says it holds, by kind: each is a whole copy of some of
    /// the content, so the largest is the content, and none is added to another.
    finished: std::collections::BTreeMap<String, u64>,
    /// What the usage of the answer's own end said, when it had one.
    usage: Option<Strict>,
    /// The usage the gateway's adapter read from the events of the answer's end.
    event_usage: Option<u64>,
    /// The input the provider counted before the end (a cumulative count), the last one.
    progress_input: Option<u64>,
    /// Whether the answer came to a clean end: a `Done`, or a completed or incomplete response. A failure is not a clean end.
    clean: bool,
    /// Whether the answer's end was seen, clean or not.
    pub ended: bool,
    /// Whether a count the provider gave could not be read, by the adapter or by [`strict`]: the call is then counted by its estimate.
    unreadable: bool,
}

fn of_usage(usage: &Usage) -> Option<u64> {
    let counted = usage
        .total_tokens
        .max(usage.input_tokens.saturating_add(usage.output_tokens));
    (counted > 0).then_some(counted)
}

impl Observed {
    /// Say that a count the provider gave could not be read (the adapter of a whole answer says so).
    pub fn mark_unreadable(&mut self) {
        self.unreadable = true;
    }

    /// What the provider counted and the answer ended cleanly with: the only count that is final.
    #[must_use]
    pub fn reported(&self) -> Option<u64> {
        if self.unreadable || !self.clean {
            return None;
        }
        match self.usage {
            Some(Strict::Counted(n)) => Some(n),
            Some(Strict::Unreadable) => None,
            None => self.event_usage,
        }
    }

    /// The bytes of content the provider produced: the pieces the caller got and the pieces held back, or what the finished events say
    /// they hold, whichever is larger. The same bytes seen in two forms (the deltas of a tool call's arguments and its finished item)
    /// count once.
    #[must_use]
    pub fn content_bytes(&self) -> u64 {
        let finished = self.finished.values().copied().max().unwrap_or(0);
        self.deltas.saturating_add(self.held).max(finished)
    }

    /// How the call ended, for [`OwnCall::settle`].
    #[must_use]
    pub fn outcome(&self) -> Outcome {
        Outcome {
            reported: self.reported(),
            partial_input: self.progress_input.filter(|n| *n > 0),
            text_bytes: self.content_bytes(),
        }
    }

    /// What the gateway's own events say. The content that the caller gets is read from the answer's bytes ([`observe`]), which is
    /// every wire's rendering of these events; what is read here is what the bytes do not carry.
    fn see_events(&mut self, events: &[Event]) {
        for event in events {
            match event {
                Event::Held { bytes } => self.held = self.held.saturating_add(*bytes),
                // The finished call is rendered into the bytes now: what was held for it is no longer held.
                Event::ToolCall { arguments, .. } => {
                    self.held = self.held.saturating_sub(arguments.len() as u64);
                }
                Event::Progress { usage } => {
                    self.unreadable |= usage.unreadable;
                    self.progress_input = Some(usage.input_tokens);
                }
                Event::Done { meta, .. } => {
                    self.ended = true;
                    self.clean = true;
                    if let Some(usage) = &meta.usage {
                        self.unreadable |= usage.unreadable;
                        self.event_usage = of_usage(usage);
                    }
                }
                Event::Failed { .. } => {
                    self.ended = true;
                }
                _ => {}
            }
        }
    }
}

/// The members that are not content: ids and types, and the words that only say what an item is (its role, its status, its object).
const NOT_CONTENT: [&str; 11] = [
    "id",
    "type",
    "item_id",
    "call_id",
    "response_id",
    "container_id",
    "role",
    "status",
    "object",
    "model",
    "phase",
];

/// The bytes of every string in a JSON value, except what is an id or a type; an image counts a flat amount, whatever its size (the
/// same [`IMAGE_TOKENS`] as an image in the input), and its picture is not counted as text.
fn string_bytes(value: &Value) -> u64 {
    match value {
        // A picture given as a data URL is one image, whatever the length of its text.
        Value::String(text) if text.starts_with("data:image") => IMAGE_TOKENS * 4,
        Value::String(text) => text.len() as u64,
        Value::Array(items) => items.iter().map(string_bytes).sum(),
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str) == Some("image_generation_call") {
                return IMAGE_TOKENS * 4;
            }
            map.iter()
                .filter(|(key, _)| {
                    !NOT_CONTENT.contains(&key.as_str()) && key.as_str() != "logprobs"
                })
                .map(|(_, member)| string_bytes(member))
                .sum()
        }
        _ => 0,
    }
}

/// The content of an event or a body, counted by what kind of event it is. Every kind that sends the caller content is here, in
/// one place:
///
/// * `….partial_image`: a flat amount for the picture;
/// * `….delta` (`output_text`, `reasoning_text`, `reasoning_summary_text`, `refusal`, `function_call_arguments`,
///   `custom_tool_call_input`, `mcp_call_arguments`, `audio.transcript`, `code_interpreter_call`, and any kind not known yet): every
///   string in `delta`, whether it is one string or an object;
/// * `….done` (`output_text.done`, `content_part.done`, `output_item.done`, …): every string in the event but its ids and types, as a
///   whole copy by kind. An item holds its code and outputs (interpreter), its output (MCP), its diff (patch), its commands (shell),
///   its encrypted content (reasoning), its refusal parts, its arguments and its text; an image in it counts a flat amount;
/// * any other event that has a `delta` or a `text`: those bytes (an event kind that is not known counts its bytes, not 0);
/// * a whole body: its output items, as a finished copy.
fn count_content(kind: &str, value: &Value, seen: &mut Observed) {
    if kind.ends_with(".partial_image") {
        seen.deltas = seen.deltas.saturating_add(IMAGE_TOKENS * 4);
    } else if kind.ends_with(".delta") {
        seen.deltas = seen
            .deltas
            .saturating_add(value.get("delta").map_or(0, string_bytes));
    } else if kind.ends_with(".done") {
        *seen.finished.entry(kind.to_owned()).or_default() += string_bytes(value);
    } else if !matches!(
        kind,
        "" | "response.created"
            | "response.in_progress"
            | "response.queued"
            | "response.completed"
            | "response.incomplete"
            | "response.failed"
            | "error"
    ) {
        seen.deltas = seen.deltas.saturating_add(
            value.get("delta").map_or(0, string_bytes) + value.get("text").map_or(0, string_bytes),
        );
    }
}

fn clean_error() -> Value {
    json!({"code": "provider_error", "message": PROVIDER_ERROR})
}

/// Replace what is the provider's own in one JSON value: an `error` event, the `error` of a response or of a body. `true` when
/// something was replaced.
fn scrub_value(value: &mut Value) -> bool {
    let Some(object) = value.as_object_mut() else {
        return false;
    };
    if object.get("type").and_then(Value::as_str) == Some("error") {
        *value = json!({"type": "error", "code": "provider_error", "message": PROVIDER_ERROR});
        return true;
    }
    let mut changed = false;
    if let Some(error) = object.get_mut("error")
        && !error.is_null()
    {
        *error = clean_error();
        changed = true;
    }
    if let Some(response) = object.get_mut("response").and_then(Value::as_object_mut)
        && let Some(error) = response.get_mut("error")
        && !error.is_null()
    {
        *error = clean_error();
        changed = true;
    }
    changed
}

/// What one event or one body tells the count.
fn observe(value: &Value, seen: &mut Observed) {
    let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
    let usage = value
        .get("response")
        .and_then(|r| r.get("usage"))
        .or_else(|| value.get("usage"))
        .filter(|u| u.is_object());
    count_content(kind, value, seen);
    match kind {
        // A clean end: its usage is the provider's count.
        "response.completed" | "response.incomplete" => {
            seen.ended = true;
            seen.clean = true;
            if let Some(usage) = usage {
                seen.usage = Some(strict(usage));
            }
        }
        // A failure is an end, not a clean one: whatever count it carries is not final.
        "response.failed" | "error" => seen.ended = true,
        "" if usage.is_some() || value.get("status").is_some() => {
            // A whole body.
            seen.ended = true;
            let failed = value.get("status").and_then(Value::as_str) == Some("failed")
                || value.get("error").is_some_and(|e| !e.is_null());
            if !failed {
                seen.clean = true;
                if let Some(usage) = usage {
                    seen.usage = Some(strict(usage));
                }
            }
        }
        _ => {}
    }
}

/// Reads an SSE stream a whole event at a time, and writes it again without what is the provider's own. An event that is no JSON,
/// a comment and a field of no event are dropped: a provider's words could be in them.
pub struct SseScrub {
    held: Vec<u8>,
    /// The most of one event that is held while its end is waited for.
    max_event: usize,
    /// Whether the stream is being assembled into one answer: nothing is passed on, and only the last terminal event is kept.
    assembling: bool,
    terminal: Option<Value>,
}

impl Default for SseScrub {
    fn default() -> Self {
        Self {
            held: Vec::new(),
            max_event: MAX_EVENT,
            assembling: false,
            terminal: None,
        }
    }
}

fn find_end(buf: &[u8]) -> Option<(usize, usize)> {
    let lf = buf.windows(2).position(|w| w == b"\n\n").map(|i| (i, 2));
    let crlf = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| (i, 4));
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (a, b) => a.or(b),
    }
}

impl SseScrub {
    /// A scrub that assembles the stream into one answer: it passes nothing on and keeps only the last terminal event, which may be as
    /// large as [`MAX_ASSEMBLED_EVENT`]. The deltas are counted as they come and not stored.
    #[must_use]
    pub fn assembling() -> Self {
        Self {
            max_event: MAX_ASSEMBLED_EVENT,
            assembling: true,
            ..Self::default()
        }
    }

    /// Whether this scrub assembles the stream into one answer.
    #[must_use]
    pub fn is_assembling(&self) -> bool {
        self.assembling
    }

    /// The `response` of the last terminal event seen (`response.completed`, `.incomplete` or `.failed`), as the JSON an unstreamed call
    /// returns.
    #[must_use]
    pub fn whole(&self) -> Option<Bytes> {
        self.terminal
            .as_ref()
            .and_then(|event| event.get("response"))
            .map(|response| Bytes::from(response.to_string()))
    }

    /// Take bytes of the stream; give back the whole events they complete, cleaned.
    pub fn push(&mut self, raw: &[u8], seen: &mut Observed) -> Bytes {
        self.held.extend_from_slice(raw);
        let mut out = Vec::new();
        while let Some((at, len)) = find_end(&self.held) {
            let block: Vec<u8> = self.held.drain(..at + len).collect();
            let cleaned = clean_block(&block[..at], seen, &mut self.terminal);
            if !self.assembling {
                out.extend_from_slice(&cleaned);
            }
        }
        if self.held.len() > self.max_event {
            self.held.clear();
        }
        Bytes::from(out)
    }

    /// The stream ended: an event that never got its blank line is cleaned like the others.
    pub fn finish(&mut self, seen: &mut Observed) -> Bytes {
        let rest = std::mem::take(&mut self.held);
        if rest.iter().all(u8::is_ascii_whitespace) {
            return Bytes::new();
        }
        let cleaned = clean_block(&rest, seen, &mut self.terminal);
        if self.assembling {
            Bytes::new()
        } else {
            Bytes::from(cleaned)
        }
    }
}

fn clean_block(block: &[u8], seen: &mut Observed, terminal: &mut Option<Value>) -> Vec<u8> {
    let text = String::from_utf8_lossy(block);
    let data: Vec<&str> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(|rest| rest.strip_prefix(' ').unwrap_or(rest))
        .collect();
    if data.is_empty() {
        return Vec::new();
    }
    let Ok(mut value) = serde_json::from_str::<Value>(&data.join("\n")) else {
        return Vec::new();
    };
    observe(&value, seen);
    let kind = value.get("type").and_then(Value::as_str).map(str::to_owned);
    let changed = scrub_value(&mut value);
    if matches!(
        value.get("type").and_then(Value::as_str),
        Some("response.completed" | "response.incomplete" | "response.failed")
    ) {
        *terminal = Some(value.clone());
    }
    if !changed {
        let mut original = block.to_vec();
        original.extend_from_slice(b"\n\n");
        return original;
    }
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or(kind);
    let mut out = String::new();
    if let Some(kind) = kind {
        out.push_str("event: ");
        out.push_str(&kind);
        out.push('\n');
    }
    out.push_str("data: ");
    out.push_str(&value.to_string());
    out.push_str("\n\n");
    out.into_bytes()
}

/// A whole answer (a JSON body of a `2xx`), cleaned. `None` when it is not a JSON object: it is not an answer.
#[must_use]
pub fn scrub_body(body: &[u8], seen: &mut Observed) -> Option<Bytes> {
    let mut value: Value = serde_json::from_slice(body).ok()?;
    if !value.is_object() {
        return None;
    }
    observe(&value, seen);
    seen.ended = true;
    if let Some(output) = value.get("output") {
        *seen.finished.entry("body".to_owned()).or_default() += string_bytes(output);
    }
    if scrub_value(&mut value) {
        Some(Bytes::from(value.to_string()))
    } else {
        Some(Bytes::copy_from_slice(body))
    }
}

/// Whether a provider's `400` says it does not stream: its error names `stream` as its `param` (the shape of OpenAI's errors, which the
/// providers of the closed list share).
#[must_use]
pub fn refuses_streaming(body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(|e| e.get("param"))
                .and_then(Value::as_str)
                .map(|param| param == "stream")
        })
        .unwrap_or(false)
}

/// A streamed answer of a call on a person's own key.
pub struct Watched {
    inner: BoxStream<'static, Result<Chunk, ProviderError>>,
    scrub: SseScrub,
    seen: Observed,
    call: Option<OwnCall>,
}

impl Watched {
    /// `inner`, cleaned and watched for `call`.
    #[must_use]
    pub fn new(inner: BoxStream<'static, Result<Chunk, ProviderError>>, call: OwnCall) -> Self {
        Self {
            inner,
            scrub: SseScrub::default(),
            seen: Observed::default(),
            call: Some(call),
        }
    }

    /// `inner`, assembled into one answer: nothing is passed on, and [`Self::whole`] gives the answer once the stream has ended.
    #[must_use]
    pub fn assembling(
        inner: BoxStream<'static, Result<Chunk, ProviderError>>,
        call: OwnCall,
    ) -> Self {
        Self {
            inner,
            scrub: SseScrub::assembling(),
            seen: Observed::default(),
            call: Some(call),
        }
    }

    /// Whether the answer's last event (clean or not) has been seen.
    #[must_use]
    pub fn ended(&self) -> bool {
        self.seen.ended
    }

    /// The assembled answer: the `response` of the last terminal event.
    #[must_use]
    pub fn whole(&self) -> Option<Bytes> {
        self.scrub.whole()
    }

    /// Settle the call now and wait for it: an answer that is returned has been counted.
    pub async fn settle_now(&mut self) {
        if let Some(call) = self.call.take() {
            call.settle(self.seen.outcome()).await;
        }
    }

    /// What the provider counted and the answer ended cleanly with, as far as it has been seen.
    #[must_use]
    pub fn reported(&self) -> Option<u64> {
        self.seen.reported()
    }

    /// Settle at the end of the stream, from a task of its own. An assembled answer is not settled here: its reader settles it and
    /// waits for it ([`Self::settle_now`]) before the answer is returned.
    fn settle_streamed(&mut self) {
        if !self.scrub.is_assembling() {
            self.settle();
        }
    }

    /// Settle the call now, from a task of its own, with what has been seen.
    fn settle(&mut self) {
        if let Some(call) = self.call.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(call.settle(self.seen.outcome()));
        }
    }
}

impl Stream for Watched {
    type Item = Result<Chunk, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                this.seen.see_events(&chunk.events);
                let raw = if chunk.raw.is_empty() {
                    Bytes::new()
                } else {
                    this.scrub.push(&chunk.raw, &mut this.seen)
                };
                if this.seen.ended {
                    this.settle_streamed();
                }
                Poll::Ready(Some(Ok(Chunk {
                    raw,
                    events: chunk.events,
                })))
            }
            Poll::Ready(Some(Err(error))) => {
                this.settle_streamed();
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => {
                let rest = this.scrub.finish(&mut this.seen);
                this.settle_streamed();
                if rest.is_empty() {
                    Poll::Ready(None)
                } else {
                    Poll::Ready(Some(Ok(Chunk {
                        raw: rest,
                        events: Vec::new(),
                    })))
                }
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        // The caller left, or the answer was dropped before its end: counted by what has been seen.
        self.settle();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_usage_is_read_strictly() {
        let read = |v: Value| strict(&v);
        assert_eq!(
            read(json!({"input_tokens": 5000, "output_tokens": 500, "total_tokens": 0})),
            Strict::Counted(5500)
        );
        assert_eq!(
            read(json!({"input_tokens": 3, "output_tokens": 4})),
            Strict::Counted(7)
        );
        assert_eq!(
            read(json!({"input_tokens": 3, "output_tokens": 4, "total_tokens": 9})),
            Strict::Counted(9)
        );
        for bad in [
            json!({"input_tokens": 0, "output_tokens": 0}),
            json!({"input_tokens": -5, "output_tokens": 7}),
            json!({"input_tokens": 1e30, "output_tokens": 7}),
            json!({"input_tokens": 18_446_744_073_709_551_615_u64, "output_tokens": 7}),
            json!({"total_tokens": 7}),
            json!({}),
        ] {
            assert_eq!(strict(&bad), Strict::Unreadable, "{bad}");
        }
    }

    #[test]
    fn an_error_of_the_provider_is_replaced_whole_event_at_a_time() {
        let mut seen = Observed::default();
        let mut scrub = SseScrub::default();
        let one = b"event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"SECRET words\"}}}\n\n";
        // The event comes in two pieces: nothing is passed on before it is whole.
        assert!(scrub.push(&one[..30], &mut seen).is_empty());
        let out = scrub.push(&one[30..], &mut seen);
        let text = String::from_utf8(out.to_vec()).unwrap();
        assert!(!text.contains("SECRET"), "{text}");
        assert!(text.contains(PROVIDER_ERROR));
        let out = scrub.push(
            b"data: {\"type\":\"error\",\"message\":\"SECRET\"}\n\n",
            &mut seen,
        );
        let text = String::from_utf8(out.to_vec()).unwrap();
        assert!(
            !text.contains("SECRET") && text.contains("event: error"),
            "{text}"
        );
        // Not JSON, a comment: dropped.
        assert!(
            scrub
                .push(b"data: SECRET not json\n\n: SECRET\n\n", &mut seen)
                .is_empty()
        );
        // A good event is passed on as it came.
        let good = b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"abcd\"}\n\n";
        assert_eq!(&scrub.push(good, &mut seen)[..], &good[..]);
    }

    #[test]
    fn a_body_with_an_error_is_cleaned_and_a_body_that_is_no_object_is_none() {
        let mut seen = Observed::default();
        let body = json!({"status": "failed", "error": {"message": "SECRET"}, "usage": {"input_tokens": 2, "output_tokens": 3}});
        let out = scrub_body(body.to_string().as_bytes(), &mut seen).unwrap();
        assert!(!String::from_utf8_lossy(&out).contains("SECRET"));
        // A failed answer is not a clean end: its count is not final.
        assert_eq!(seen.reported(), None);
        let mut done = Observed::default();
        let ok = json!({"status": "completed", "usage": {"input_tokens": 2, "output_tokens": 3}});
        scrub_body(ok.to_string().as_bytes(), &mut done).unwrap();
        assert_eq!(done.reported(), Some(5));
        assert!(scrub_body(b"SECRET", &mut Observed::default()).is_none());
        assert!(scrub_body(b"[1]", &mut Observed::default()).is_none());
    }
}

//! N clients, each holding one stream at a time and starting the next when it ends, so N stays constant.
//! A client checks what it reads: a compact stream must be one header, the text in order, one trailer and
//! nothing after it; an SSE stream must reach `response.completed`. A stream that fails a check counts by class.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use adam_llm_stream::{Decoder, Item};
use futures_util::StreamExt;
use tokio::sync::{Mutex, watch};

/// What the clients ask the gateway for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// `Accept: application/cbor-seq`.
    Compact,
    /// `Accept: text/event-stream`.
    Sse,
}

/// What the rig tells every client.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Control {
    /// Clients with an index below this hold a stream.
    pub target: usize,
    /// No new stream starts; the ones open finish.
    pub stop: bool,
    /// Clients flagged as leavers drop their open stream when this changes, and start a new one.
    pub leave_epoch: u64,
}

/// Counts, shared by every client.
#[derive(Default)]
pub struct Stats {
    /// Streams opened.
    pub started: AtomicU64,
    /// Streams that passed every check.
    pub whole: AtomicU64,
    /// Streams a leaver dropped on purpose.
    pub left: AtomicU64,
    /// Streams that failed a check or the connection.
    pub failed: AtomicU64,
    /// Streams open now.
    pub inflight: AtomicI64,
    /// Failures by class.
    pub classes: Mutex<BTreeMap<String, u64>>,
}

/// How one stream ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Whole and correct.
    Whole,
    /// Dropped by the client on purpose.
    Left,
    /// Failed, with a class.
    Failed(&'static str),
}

/// What one client needs.
pub struct Client {
    /// Its index; it holds a stream while `index < target`.
    pub index: usize,
    /// The HTTP client (bound to one of the loopback addresses).
    pub http: reqwest::Client,
    /// `http://host:port/openai/v1/responses` of the gateway (its default surface prefix), or of the stub.
    pub url: String,
    /// The catalogue model it asks for.
    pub model: String,
    /// Compact or SSE.
    pub mode: Mode,
    /// Tokens in each answer.
    pub tokens: usize,
    /// The text every answer has.
    pub expected: std::sync::Arc<String>,
    /// Whether this client drops its stream on `leave_epoch`.
    pub leaver: bool,
}

impl Client {
    /// Hold streams until told to stop.
    pub async fn run(self, stats: std::sync::Arc<Stats>, mut ctl: watch::Receiver<Control>) {
        loop {
            let at = match ctl.wait_for(|c| c.stop || c.target > self.index).await {
                Ok(c) => *c,
                Err(_) => return,
            };
            if at.stop {
                return;
            }
            stats.started.fetch_add(1, Ordering::Relaxed);
            stats.inflight.fetch_add(1, Ordering::Relaxed);
            let outcome = self.one(&mut ctl, at.leave_epoch).await;
            stats.inflight.fetch_sub(1, Ordering::Relaxed);
            match outcome {
                Outcome::Whole => {
                    stats.whole.fetch_add(1, Ordering::Relaxed);
                }
                Outcome::Left => {
                    stats.left.fetch_add(1, Ordering::Relaxed);
                }
                Outcome::Failed(class) => {
                    stats.failed.fetch_add(1, Ordering::Relaxed);
                    *stats
                        .classes
                        .lock()
                        .await
                        .entry(class.to_owned())
                        .or_default() += 1;
                    // A refused or reset connection must not become a hot loop.
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }
        }
    }

    async fn one(&self, ctl: &mut watch::Receiver<Control>, epoch: u64) -> Outcome {
        let accept = match self.mode {
            Mode::Compact => "application/cbor-seq",
            Mode::Sse => "text/event-stream",
        };
        let body = serde_json::json!({"model": self.model, "input": "load", "stream": true,
            "max_output_tokens": self.tokens});
        let sent = self
            .http
            .post(&self.url)
            .header("accept", accept)
            .json(&body)
            .send()
            .await;
        let response = match sent {
            Ok(r) => r,
            Err(_) => return Outcome::Failed("connect"),
        };
        if response.status() != reqwest::StatusCode::OK {
            return Outcome::Failed("status");
        }
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let wanted = match self.mode {
            Mode::Compact => "application/cbor-seq",
            Mode::Sse => "text/event-stream",
        };
        if !content_type.starts_with(wanted) {
            return Outcome::Failed("content_type");
        }
        let read = self.read(response);
        if self.leaver {
            tokio::select! {
                outcome = read => outcome,
                _ = ctl.wait_for(|c| c.leave_epoch != epoch) => Outcome::Left,
            }
        } else {
            read.await
        }
    }

    async fn read(&self, response: reqwest::Response) -> Outcome {
        let mut body = response.bytes_stream();
        match self.mode {
            Mode::Compact => {
                let mut decoder = Decoder::new();
                let mut check = CompactCheck::default();
                while let Some(chunk) = body.next().await {
                    let Ok(chunk) = chunk else {
                        return Outcome::Failed("cut");
                    };
                    let Ok(items) = decoder.push(&chunk) else {
                        return Outcome::Failed("decode");
                    };
                    for item in items {
                        if let Some(class) = check.item(item) {
                            return Outcome::Failed(class);
                        }
                    }
                }
                match check.finish(&decoder, &self.expected, self.tokens) {
                    None => Outcome::Whole,
                    Some(class) => Outcome::Failed(class),
                }
            }
            Mode::Sse => {
                const MARK: &[u8] = b"response.completed";
                let mut seen = false;
                let mut carry: Vec<u8> = Vec::new();
                while let Some(chunk) = body.next().await {
                    let Ok(chunk) = chunk else {
                        return Outcome::Failed("cut");
                    };
                    carry.extend_from_slice(&chunk);
                    if carry.windows(MARK.len()).any(|w| w == MARK) {
                        seen = true;
                    }
                    if carry.windows(15).any(|w| w == b"response.failed") {
                        return Outcome::Failed("provider_failed");
                    }
                    let keep = carry.len().saturating_sub(MARK.len());
                    carry.drain(..keep);
                }
                if seen {
                    Outcome::Whole
                } else {
                    Outcome::Failed("no_completed")
                }
            }
        }
    }
}

/// End the run's clients and let go of their connections.
///
/// Tells every client to stop, waits (up to `within`) until no stream is open, then drops the HTTP clients, which
/// closes their pooled keep-alive connections. Until then each idle connection still costs the gateway about 33 KB,
/// so an RSS read before this returns measures open connections, not freed memory. The tasks of the clients hold
/// clones of the `reqwest::Client`s; they return on `stop`, so dropping the caller's handles is what ends the last
/// reference. Returns the streams still open when the wait ended (0 when all finished in time).
pub async fn stop_and_release(
    control: &watch::Sender<Control>,
    stats: &Stats,
    https: Vec<reqwest::Client>,
    within: Duration,
) -> i64 {
    control.send_modify(|c| c.stop = true);
    let until = tokio::time::Instant::now() + within;
    while stats.inflight.load(Ordering::Relaxed) > 0 && tokio::time::Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    drop(https);
    // The client tasks drop their clones as they see `stop`; give them the scheduler once.
    tokio::task::yield_now().await;
    stats.inflight.load(Ordering::Relaxed)
}

/// The order and content of a compact stream: header, text, trailer.
#[derive(Default)]
pub struct CompactCheck {
    header: bool,
    trailer: Option<(u64, u64)>,
    text: String,
}

impl CompactCheck {
    /// Feed one item; a class when it breaks the rules.
    pub fn item(&mut self, item: Item) -> Option<&'static str> {
        if self.trailer.is_some() {
            return Some("after_trailer");
        }
        match item {
            Item::Header { .. } if self.header => Some("second_header"),
            Item::Header { .. } => {
                self.header = true;
                None
            }
            _ if !self.header && !matches!(item, Item::KeepAlive) => Some("no_header"),
            Item::Text(text) => {
                self.text.push_str(&text);
                None
            }
            Item::Trailer {
                input_tokens,
                output_tokens,
                ..
            } => {
                self.trailer = Some((input_tokens, output_tokens));
                None
            }
            Item::Error { .. } => Some("error_item"),
            Item::KeepAlive | Item::Reasoning(_) | Item::ToolCall { .. } | Item::Unknown(_) => None,
        }
    }

    /// At the end of the body: a class when the stream is not whole and correct.
    #[must_use]
    pub fn finish(&self, decoder: &Decoder, expected: &str, tokens: usize) -> Option<&'static str> {
        if decoder.finish().is_err() || self.trailer.is_none() {
            return Some("truncated");
        }
        if self.text != expected {
            return Some("wrong_text");
        }
        match self.trailer {
            Some((_, out)) if out == tokens as u64 => None,
            _ => Some("wrong_usage"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adam_llm_stream::{Stop, encode};

    fn feed(items: &[Item]) -> (CompactCheck, Decoder, Option<&'static str>) {
        let mut decoder = Decoder::new();
        let mut check = CompactCheck::default();
        let mut bytes = Vec::new();
        for item in items {
            encode(item, &mut bytes);
        }
        let mut class = None;
        for item in decoder.push(&bytes).unwrap() {
            class = class.or(check.item(item));
        }
        (check, decoder, class)
    }

    fn header() -> Item {
        Item::Header {
            id: "r".into(),
            model: "m".into(),
            created: None,
        }
    }

    fn trailer(out: u64) -> Item {
        Item::Trailer {
            stop: Stop::Stop,
            input_tokens: 1,
            output_tokens: out,
            cached_input_tokens: None,
            reasoning_output_tokens: None,
        }
    }

    #[test]
    fn a_whole_compact_stream_passes() {
        let (check, decoder, class) = feed(&[
            header(),
            Item::Text("a ".into()),
            Item::Text("b ".into()),
            trailer(2),
        ]);
        assert_eq!(class, None);
        assert_eq!(check.finish(&decoder, "a b ", 2), None);
    }

    #[test]
    fn each_way_to_break_the_stream_has_its_class() {
        let (check, decoder, _) = feed(&[header(), Item::Text("a ".into())]);
        assert_eq!(check.finish(&decoder, "a ", 1), Some("truncated"));
        let (check, decoder, _) = feed(&[header(), Item::Text("b ".into()), trailer(1)]);
        assert_eq!(check.finish(&decoder, "a ", 1), Some("wrong_text"));
        let (check, decoder, _) = feed(&[header(), Item::Text("a ".into()), trailer(9)]);
        assert_eq!(check.finish(&decoder, "a ", 1), Some("wrong_usage"));
        assert_eq!(feed(&[Item::Text("a".into())]).2, Some("no_header"));
        assert_eq!(feed(&[header(), header()]).2, Some("second_header"));
        assert_eq!(
            feed(&[header(), trailer(0), Item::Text("x".into())]).2,
            Some("after_trailer")
        );
    }
}

//! The stub upstream: `POST /v1/responses` answers with the Responses SSE events of a made-up answer, at a set pace.
//! Every event is built once at start, so a stream costs the stub a timer and a clone of `Bytes`.
//! The events follow the shape in the study: one delta per token, then the done events that repeat the whole
//! text, then `response.completed` with the usage.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post};
use bytes::Bytes;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::time::{Interval, MissedTickBehavior};

/// Input tokens the stub reports.
pub const INPUT_TOKENS: u64 = 18;

/// What the stub does.
#[derive(Clone, Copy, Debug)]
pub struct StubConfig {
    /// Tokens (delta events) in each answer.
    pub tokens: usize,
    /// Tokens a second.
    pub tps: f64,
    /// Seconds to stop in the middle of the answer (mimics reasoning). 0 for none.
    pub pause_secs: u64,
    /// Percent of answers that end with `response.failed` in the middle.
    pub fail_pct: u64,
    /// Percent of answers whose connection is cut in the middle.
    pub close_pct: u64,
}

/// The text of token `i`.
#[must_use]
pub fn token(i: usize) -> String {
    format!("w{i} ")
}

/// The whole answer text of `tokens` tokens.
#[must_use]
pub fn answer_text(tokens: usize) -> String {
    (0..tokens).map(token).collect()
}

fn sse(kind: &str, data: &serde_json::Value) -> Bytes {
    Bytes::from(format!("event: {kind}\ndata: {data}\n\n"))
}

/// The prepared stub.
pub struct Stub {
    cfg: StubConfig,
    head: Bytes,
    deltas: Vec<Bytes>,
    tail: Bytes,
    failed: Bytes,
    seq: AtomicU64,
    /// Set by [`Stub::close_connections`]: every `serve` shuts its connections down gracefully.
    closing: watch::Sender<bool>,
}

impl Stub {
    /// Build every event.
    #[must_use]
    pub fn new(cfg: StubConfig) -> Arc<Self> {
        let text = answer_text(cfg.tokens);
        let head = sse(
            "response.created",
            &json!({"type": "response.created", "response": {"id": "resp_stub", "object": "response",
                "created_at": 1_790_000_000u64, "status": "in_progress", "model": "stub"}}),
        );
        let deltas = (0..cfg.tokens)
            .map(|i| {
                sse(
                    "response.output_text.delta",
                    &json!({"type": "response.output_text.delta", "item_id": "msg_stub", "output_index": 0,
                        "content_index": 0, "delta": token(i), "sequence_number": i + 2}),
                )
            })
            .collect();
        let part = json!({"type": "output_text", "text": text});
        let item = json!({"type": "message", "id": "msg_stub", "role": "assistant", "status": "completed",
            "content": [part.clone()]});
        let mut tail = Vec::new();
        for (kind, event) in [
            (
                "response.output_text.done",
                json!({"type": "response.output_text.done", "item_id": "msg_stub",
                "output_index": 0, "content_index": 0, "text": text}),
            ),
            (
                "response.content_part.done",
                json!({"type": "response.content_part.done", "item_id": "msg_stub",
                "output_index": 0, "content_index": 0, "part": part}),
            ),
            (
                "response.output_item.done",
                json!({"type": "response.output_item.done", "output_index": 0, "item": item.clone()}),
            ),
            (
                "response.completed",
                json!({"type": "response.completed", "response": {"id": "resp_stub",
                "object": "response", "status": "completed", "model": "stub", "output": [item],
                "usage": {"input_tokens": INPUT_TOKENS, "output_tokens": cfg.tokens,
                    "total_tokens": INPUT_TOKENS + cfg.tokens as u64,
                    "input_tokens_details": {"cached_tokens": 0},
                    "output_tokens_details": {"reasoning_tokens": 0}}}}),
            ),
        ] {
            tail.extend_from_slice(&sse(kind, &event));
        }
        let failed = sse(
            "response.failed",
            &json!({"type": "response.failed", "response": {"id": "resp_stub", "status": "failed"}}),
        );
        Arc::new(Self {
            cfg,
            head,
            deltas,
            tail: Bytes::from(tail),
            failed,
            seq: AtomicU64::new(0),
            closing: watch::channel(false).0,
        })
    }

    /// Whether this answer is one of the `pct` percent, spread evenly over the answers.
    fn picked(&self, n: u64, pct: u64, salt: u64) -> bool {
        pct > 0 && (n.wrapping_mul(2_654_435_761).wrapping_add(salt) >> 7) % 100 < pct
    }

    fn interval(&self) -> Interval {
        let mut tick = tokio::time::interval(Duration::from_secs_f64(1.0 / self.cfg.tps));
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        tick
    }

    fn answer(self: Arc<Self>) -> impl futures_util::Stream<Item = Result<Bytes, io::Error>> {
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        let fail = self.picked(n, self.cfg.fail_pct, 11);
        let close = self.picked(n, self.cfg.close_pct, 29);
        async_stream::stream! {
            yield Ok(self.head.clone());
            let mut tick = self.interval();
            let middle = self.cfg.tokens / 2;
            for (i, delta) in self.deltas.iter().enumerate() {
                tick.tick().await;
                if i == middle {
                    if close {
                        yield Err(io::Error::new(io::ErrorKind::ConnectionReset, "cut by the stub"));
                        return;
                    }
                    if fail {
                        yield Ok(self.failed.clone());
                        return;
                    }
                    if self.cfg.pause_secs > 0 {
                        tokio::time::sleep(Duration::from_secs(self.cfg.pause_secs)).await;
                    }
                }
                yield Ok(delta.clone());
            }
            yield Ok(self.tail.clone());
        }
    }

    /// Serve on `listener` until the task is dropped or [`Stub::close_connections`] is called.
    ///
    /// # Errors
    /// The listener failed.
    pub async fn serve(self: Arc<Self>, listener: TcpListener) -> io::Result<()> {
        let mut closing = self.closing.subscribe();
        let app = Router::new()
            .route("/v1/responses", post(responses))
            .route("/responses", post(responses))
            .route("/healthz", get(|| async { StatusCode::OK }))
            .with_state(self);
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                // An error means the stub was dropped: nothing left to wait for.
                let _ = closing.wait_for(|c| *c).await;
            })
            .await
    }

    /// Close the idle keep-alive connections of every `serve`, and let each `serve` return once its open
    /// streams have ended. The rig calls it after the clients stopped, so the gateway's upstream connections
    /// are closed from this side too and the RSS read after a drain does not count them.
    pub fn close_connections(&self) {
        self.closing.send_replace(true);
    }
}

async fn responses(State(stub): State<Arc<Stub>>, _body: Bytes) -> Response {
    let mut response = Response::new(Body::from_stream(stub.answer()));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    #[tokio::test(start_paused = true)]
    async fn an_answer_is_head_deltas_and_the_tail_at_the_set_pace() {
        let stub = Stub::new(StubConfig {
            tokens: 4,
            tps: 10.0,
            pause_secs: 0,
            fail_pct: 0,
            close_pct: 0,
        });
        let started = tokio::time::Instant::now();
        let parts: Vec<Bytes> = stub.answer().map(|p| p.unwrap()).collect().await;
        assert_eq!(parts.len(), 1 + 4 + 1);
        assert!(parts[0].starts_with(b"event: response.created"));
        assert!(parts[5].windows(18).any(|w| w == b"response.completed"));
        // Four ticks at 10 a second: the first at once, then 100 ms apart.
        assert_eq!(started.elapsed(), Duration::from_millis(300));
    }

    #[tokio::test(start_paused = true)]
    async fn a_cut_answer_ends_in_an_error_and_a_failed_one_in_response_failed() {
        let cut = Stub::new(StubConfig {
            tokens: 4,
            tps: 10.0,
            pause_secs: 0,
            fail_pct: 0,
            close_pct: 100,
        });
        let last = cut.answer().collect::<Vec<_>>().await.pop().unwrap();
        assert!(last.is_err());
        let failed = Stub::new(StubConfig {
            tokens: 4,
            tps: 10.0,
            pause_secs: 0,
            fail_pct: 100,
            close_pct: 0,
        });
        let last = failed
            .answer()
            .collect::<Vec<_>>()
            .await
            .pop()
            .unwrap()
            .unwrap();
        assert!(last.starts_with(b"event: response.failed"));
    }
}

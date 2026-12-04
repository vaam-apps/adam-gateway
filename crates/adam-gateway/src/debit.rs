//! The debit (ADR-0058, amended 2026-12-03; the owner: "Gateway debits"): after each metered answer the gateway hands
//! adam-treasury the call's tokens, once, and adam-treasury rates them by its price book, converts to the payer's currency
//! and takes them off the balance. Without this, `getAllowed` would pass for ever: nothing else moves a balance down.
//!
//! * **What is sent.** One `recordRawUsage` call per metered answer, from the same [`UsageEvent`] the usage log carries,
//!   so the debit and the usage record cannot disagree: three raw events at most, `tokens.input` (fresh input, that is
//!   the prompt less its cached tokens), `tokens.cached` and `tokens.output` (reasoning included), each with the
//!   dimension `model` (the catalogue id). Cache writes are part of the prompt, priced as input: the collector's formula
//!   (`tests/collector_formula.rs`). The event ids are the gateway's `event_id` and a meter suffix, so a retry is a
//!   replay. The payer is `account_id`: the person for a call through the edge and, on the signed-agent path, the person
//!   whose device signed the prompt, never the agent (ADR-0079). No currency: adam-treasury chooses it (decision of
//!   2026-12-02).
//! * **Not on the answer's path.** [`DebitQueue::submit`] never waits: it puts the event on a bounded queue and returns.
//!   Workers send it after the answer has gone.
//! * **At least once, bounded.** A worker retries an unreachable adam-treasury (or a 5xx) with exponential backoff and
//!   jitter until it answers; the event id makes every repeat safe. A refusal that retrying does not change (an unpriced
//!   model, a 4xx: a deployment or price-book fault) is logged with its rule, counted and dropped. When adam-treasury is
//!   down so long that the queue is full, new events are dropped, counted (`llm_debit_total{outcome="dropped"}`) and
//!   logged with their `event_id`. Every dropped or refused event is still in the usage log (the collector's raw copy,
//!   OpenObserve and S3), from where an operator can send it again: adam-treasury takes it once by its id.
//! * **Shutdown.** The queue lives in memory. On a stop, [`DebitQueue::flush`] waits up to a bound for what is queued; a
//!   crash loses it. That is the residual loss, and the raw copy covers it.
//! * **Not debited.** Only what the usage log meters is debited: a provider error or a stream the provider cut is not
//!   (ADR-0058 decision 6), and a stream the caller left is, because the provider billed it.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use adam_billing::{Billing, Caller, ErrorClass, MeteredUsage, Stamp};
use async_trait::async_trait;
use chrono::Utc;
use tokio::sync::{Semaphore, mpsc};

use crate::telemetry::Telemetry;
use crate::usage::{UsageError, UsageEvent, UsageSink};

/// The meter of fresh input tokens in the price book.
pub const METER_INPUT: &str = "tokens.input";
/// The meter of cached input tokens in the price book.
pub const METER_CACHED: &str = "tokens.cached";
/// The meter of output tokens (reasoning included) in the price book.
pub const METER_OUTPUT: &str = "tokens.output";
/// The one dimension of every meter: the catalogue's model id.
pub const DIMENSION_MODEL: &str = "model";

/// How the debit queue behaves. The defaults are the file's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DebitSettings {
    /// Most events waiting or being sent. Past it an event is dropped and counted.
    pub queue_capacity: usize,
    /// Most calls to adam-treasury at once.
    pub concurrency: usize,
    /// The first wait before a retry.
    pub initial_backoff: Duration,
    /// The longest wait before a retry.
    pub max_backoff: Duration,
    /// The longest a stop waits for the queue to empty.
    pub flush_timeout: Duration,
}

impl Default for DebitSettings {
    fn default() -> Self {
        Self {
            queue_capacity: 10_000,
            concurrency: 4,
            initial_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(60),
            flush_timeout: Duration::from_secs(20),
        }
    }
}

/// The raw usage events of one metered call, none with a zero quantity. Empty when the call used nothing.
#[must_use]
pub fn metered(event: &UsageEvent, occurred_at: chrono::DateTime<Utc>) -> Vec<MeteredUsage> {
    let fresh = event.prompt_tokens.saturating_sub(event.cached_tokens);
    [
        (METER_INPUT, "input", fresh),
        (METER_CACHED, "cached", event.cached_tokens),
        (METER_OUTPUT, "output", event.completion_tokens),
    ]
    .into_iter()
    .filter(|(_, _, quantity)| *quantity > 0)
    .map(|(meter, suffix, quantity)| MeteredUsage {
        event_id: format!("{}:{suffix}", event.event_id),
        owner: event.account_id.clone(),
        member: event.account_id.clone(),
        meter: meter.to_owned(),
        quantity: i64::try_from(quantity).unwrap_or(i64::MAX),
        dimensions: vec![(DIMENSION_MODEL.to_owned(), event.model.clone())],
        occurred_at,
    })
    .collect()
}

/// A batch on the queue, with the stamp it is sent under.
struct Job {
    event_id: String,
    stamp: Stamp,
    events: Vec<MeteredUsage>,
}

/// The bounded queue and its workers. Cheap to clone.
#[derive(Clone)]
pub struct DebitQueue {
    sender: mpsc::Sender<Job>,
    pending: Arc<AtomicUsize>,
    telemetry: Telemetry,
    flush_timeout: Duration,
}

impl std::fmt::Debug for DebitQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DebitQueue")
            .field("pending", &self.pending.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl DebitQueue {
    /// Start the workers on the current runtime.
    #[must_use]
    pub fn spawn(billing: Arc<dyn Billing>, settings: DebitSettings, telemetry: Telemetry) -> Self {
        let (sender, mut receiver) = mpsc::channel::<Job>(settings.queue_capacity.max(1));
        let pending = Arc::new(AtomicUsize::new(0));
        let queue = Self {
            sender,
            pending: pending.clone(),
            telemetry: telemetry.clone(),
            flush_timeout: settings.flush_timeout,
        };
        let permits = Arc::new(Semaphore::new(settings.concurrency.max(1)));
        tokio::spawn(async move {
            // A permit first, then a job: a job waits in the bounded channel, never in a worker's hand, so the capacity
            // is the number waiting and the concurrency the number being sent.
            loop {
                let Ok(permit) = permits.clone().acquire_owned().await else {
                    break;
                };
                let Some(job) = receiver.recv().await else {
                    break;
                };
                let (billing, telemetry, pending) =
                    (billing.clone(), telemetry.clone(), pending.clone());
                tokio::spawn(async move {
                    send(billing.as_ref(), &telemetry, settings, job).await;
                    pending.fetch_sub(1, Ordering::SeqCst);
                    telemetry.debit_pending(-1);
                    drop(permit);
                });
            }
        });
        queue
    }

    /// Queue the debit of one metered call. Never waits and never fails the caller: a full queue drops the event, counts it
    /// and logs its id.
    pub fn submit(&self, event: &UsageEvent) {
        let events = metered(event, Utc::now());
        if events.is_empty() {
            return;
        }
        let job = Job {
            event_id: event.event_id.clone(),
            stamp: Stamp {
                owner: event.account_id.clone(),
                subject: event.account_id.clone(),
            },
            events,
        };
        self.pending.fetch_add(1, Ordering::SeqCst);
        self.telemetry.debit_pending(1);
        if let Err(error) = self.sender.try_send(job) {
            self.pending.fetch_sub(1, Ordering::SeqCst);
            self.telemetry.debit_pending(-1);
            self.telemetry.debit_outcome("dropped");
            let reason = match error {
                mpsc::error::TrySendError::Full(_) => "the debit queue is full",
                mpsc::error::TrySendError::Closed(_) => "the debit queue is closed",
            };
            tracing::error!(
                event_id = %event.event_id,
                reason,
                "a debit was dropped; it is in the usage log and adam-treasury takes it once by its id"
            );
        }
    }

    /// How many debits wait or are being sent.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.pending.load(Ordering::SeqCst)
    }

    /// Wait until the queue is empty, up to the flush timeout. For a stop: what is left after it is lost with the process.
    pub async fn flush(&self) {
        let deadline = tokio::time::Instant::now() + self.flush_timeout;
        while self.pending() > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let left = self.pending();
        if left > 0 {
            tracing::error!(
                "the gateway stopped with {left} debits unsent; they are in the usage log"
            );
        }
    }
}

/// Send one job until adam-treasury answers: retry what may succeed, drop what cannot.
async fn send(billing: &dyn Billing, telemetry: &Telemetry, settings: DebitSettings, job: Job) {
    let who = Caller::Edge(job.stamp.clone());
    let mut backoff = settings.initial_backoff;
    loop {
        match billing.record_usage(&who, &job.events).await {
            Ok(recorded) => {
                telemetry.debit_outcome(if recorded.accepted == 0 && recorded.replayed > 0 {
                    "replayed"
                } else {
                    "recorded"
                });
                return;
            }
            Err(error) if error.class() == ErrorClass::Unavailable => {
                telemetry.debit_retry();
                tracing::warn!(
                    event_id = %job.event_id,
                    class = error.word(),
                    "adam-treasury did not take a debit; it is sent again"
                );
                tokio::time::sleep(with_jitter(backoff, &job.event_id)).await;
                backoff = (backoff * 2).min(settings.max_backoff);
            }
            Err(error) => {
                telemetry.debit_outcome("refused");
                tracing::error!(
                    event_id = %job.event_id,
                    class = error.word(),
                    rule = error.rule(),
                    "adam-treasury refused a debit and it is not sent again: check the price book and adam-treasury's auth.mode; the usage log holds the event"
                );
                return;
            }
        }
    }
}

/// `backoff` plus up to a quarter of it, from the event id, so many events that failed together do not all come back
/// together.
fn with_jitter(backoff: Duration, event_id: &str) -> Duration {
    let spread = event_id.bytes().fold(0_u64, |hash, byte| {
        hash.wrapping_mul(31).wrapping_add(u64::from(byte))
    }) % 256;
    backoff + backoff / 4 * u32::try_from(spread).unwrap_or(0) / 256
}

/// The usage sink with a debit beside it: each event goes to the debit queue and then to the inner sink (the usage
/// log). The debit never delays or fails the log, and the log never the debit.
pub struct DebitingSink {
    inner: Arc<dyn UsageSink>,
    queue: DebitQueue,
}

impl DebitingSink {
    /// `inner` with `queue` beside it.
    #[must_use]
    pub fn new(inner: Arc<dyn UsageSink>, queue: DebitQueue) -> Self {
        Self { inner, queue }
    }
}

#[async_trait]
impl UsageSink for DebitingSink {
    async fn record(&self, event: UsageEvent) -> Result<(), UsageError> {
        self.queue.submit(&event);
        self.inner.record(event).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(prompt: u64, cached: u64, completion: u64) -> UsageEvent {
        UsageEvent {
            account_id: "u1".into(),
            model: "m".into(),
            azp: None,
            thread_id: None,
            message_id: None,
            event_id: "e1".into(),
            operation: "responses",
            provider: "p".into(),
            duration_ms: 1,
            first_token_ms: None,
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: prompt + completion,
            cached_tokens: cached,
            cache_write_tokens: 0,
            reasoning_tokens: None,
            trace: None,
        }
    }

    #[test]
    fn a_call_is_fresh_input_cached_input_and_output_with_the_model() {
        let at = Utc::now();
        let events = metered(&event(1000, 400, 64), at);
        let shown: Vec<(&str, &str, i64)> = events
            .iter()
            .map(|e| (e.event_id.as_str(), e.meter.as_str(), e.quantity))
            .collect();
        assert_eq!(
            shown,
            [
                ("e1:input", "tokens.input", 600),
                ("e1:cached", "tokens.cached", 400),
                ("e1:output", "tokens.output", 64)
            ]
        );
        assert!(events.iter().all(|e| e.owner == "u1"
            && e.member == "u1"
            && e.dimensions == [("model".to_owned(), "m".to_owned())]
            && e.occurred_at == at));
    }

    #[test]
    fn a_meter_with_nothing_used_is_left_out_and_a_cached_count_above_the_prompt_is_not_negative() {
        let events = metered(&event(10, 0, 0), Utc::now());
        assert_eq!(events.len(), 1);
        let odd = metered(&event(10, 30, 5), Utc::now());
        let fresh = odd.iter().find(|e| e.meter == METER_INPUT);
        assert!(fresh.is_none(), "no fresh input: {odd:?}");
        assert!(metered(&event(0, 0, 0), Utc::now()).is_empty());
    }

    #[test]
    fn the_jitter_stays_within_a_quarter_and_is_the_same_for_the_same_event() {
        let base = Duration::from_secs(8);
        for id in ["a", "b", "0194f2c4-aaaa", ""] {
            let waited = with_jitter(base, id);
            assert!(
                waited >= base && waited <= base + base / 4,
                "{id}: {waited:?}"
            );
            assert_eq!(waited, with_jitter(base, id));
        }
    }
}

//! The debit (ADR-0058, amended 2026-12-03; the owner: "Gateway debits"): after each metered answer the gateway hands
//! adam-treasury the call's tokens, once, and adam-treasury rates them by its price book, converts to the payer's currency
//! and takes them off the balance. Without this, `getAllowed` would pass for ever: nothing else moves a balance down.
//!
//! * **What is sent.** One `recordRawUsage` call per metered answer, from the same [`UsageEvent`] the usage log carries,
//!   so the debit and the usage record cannot disagree: three raw events at most, `tokens.input` (fresh input, that is
//!   the prompt less its cached tokens), `tokens.cached` and `tokens.output` (reasoning included), each with the
//!   dimension `model` (the catalogue id). Cache writes are part of the prompt, priced as input: the collector's formula
//!   (`tests/collector_formula.rs`). With `cacheWriteMeter` on they are a fourth meter, `tokens.cache_write`, sent only when
//!   the call wrote some, and the input is the prompt less the cached and the written tokens. The event ids are the gateway's `event_id` and a meter suffix, so a retry is a
//!   replay. The payer is `account_id`: the person for a call through the edge and, on the signed-agent path, the person
//!   whose device signed the prompt, never the agent (ADR-0079). No currency: adam-treasury chooses it (decision of
//!   2026-12-02).
//! * **A transcription** (`POST {openai}/audio/transcriptions`) is one raw event, `audio.seconds`: the audio's length in seconds
//!   rounded up, at least one, with the same dimension `model`. Its event id is the `event_id` and the suffix `:seconds`. No other
//!   meter is sent, since it has no tokens.
//! * **A speech call** (`POST {openai}/audio/speech`) is one raw event, `tts.characters`: the Unicode scalar values of `input`
//!   (`input.chars().count()`), with the dimension `model`. Its event id is the `event_id` and the suffix `:characters`. The
//!   reconciler reads `input_chars` from the usage record and builds the same event. No other meter is sent.
//! * **A live dictation session** (`GET {speech}/stream`) is the same meter in blocks: one `audio.seconds` event for each full minute
//!   of audio received, put on the queue as the minute completes, and one for the rest at the end, rounded up. Their ids are
//!   `<event_id>:seconds:<n>` from 0 ([`audio_blocks`]). The session's usage record (it has `upstream_audio_ms`) does not debit
//!   again, and the reconciler builds the blocks from its `billed_seconds`: the same ids and quantities.
//! * **Not on the answer's path.** [`DebitQueue::submit`] never waits: it puts the event on a bounded queue and returns.
//!   Workers send it after the answer has gone.
//! * **At least once, bounded.** A worker retries an unreachable adam-treasury (or a 5xx) with exponential backoff and
//!   jitter until it answers; the event id makes every repeat safe.
//! * **The outbox (ADR-AG-0003).** A debit that leaves the queue without `recorded` or `replayed` goes to the outbox in
//!   the gateway's Redis ([`crate::debit_outbox`]) and is sent again from there: one dropped because the queue is full,
//!   one still queued when the gateway stops, and one adam-treasury refused with an answer that retrying does not change
//!   (an unpriced model, a 4xx). The write is off the answer's path. When Redis does not answer, or there is no outbox,
//!   the debit is dropped as before: counted (`llm_debit_total{outcome="dropped"}`), logged with its `event_id`, and still
//!   in the usage log, from where an operator can send it again.
//! * **Shutdown.** The queue lives in memory. On a stop, [`DebitQueue::flush`] waits up to a bound for what is queued,
//!   then moves what is left to the outbox. A crash loses what the queue held; the usage log still has it.
//! * **Not debited.** Only what the usage log meters is debited: a provider error or a stream the provider cut is not
//!   (ADR-0058 decision 6), and a stream the caller left is, because the provider billed it.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use adam_billing::{Billing, BudgetSpend, Caller, ErrorClass, MeteredUsage, Stamp};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, mpsc, watch};

use crate::debit_outbox::{Outbox, Reason};
use crate::telemetry::Telemetry;
use crate::usage::{UsageError, UsageEvent, UsageSink};

/// The meter of fresh input tokens in the price book.
pub const METER_INPUT: &str = "tokens.input";
/// The meter of cached input tokens in the price book.
pub const METER_CACHED: &str = "tokens.cached";
/// The meter of cache-write tokens in the price book. Sent only with `budget.treasury.debit.cacheWriteMeter` on.
pub const METER_CACHE_WRITE: &str = "tokens.cache_write";
/// The meter of output tokens (reasoning included) in the price book.
pub const METER_OUTPUT: &str = "tokens.output";
/// The meter of a transcription's audio, in whole seconds rounded up, in the price book. The call's other meters are not sent: a
/// transcription has no tokens.
pub const METER_AUDIO_SECONDS: &str = "audio.seconds";
/// The meter of a speech call's input, in Unicode scalar values (`str::chars`), in the price book. The call's other meters are
/// not sent: a speech call has no tokens.
pub const METER_TTS_CHARACTERS: &str = "tts.characters";
/// The one dimension of every meter: the catalogue's model id.
pub const DIMENSION_MODEL: &str = "model";

/// The most writes to the outbox from full-queue drops at once. Past it a dropped debit is not written: counted and
/// logged as before.
const SPILLS: usize = 256;
/// The most writes to the outbox at once when a stop moves the queue there.
const STOP_SPILLS: usize = 32;
/// How long a stop waits, after `flushSecs`, for the queue to move to the outbox.
const STOP_SPILL_TIMEOUT: Duration = Duration::from_secs(5);

/// How the debit queue behaves. The defaults are the file's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DebitSettings {
    /// Most events waiting or being sent. Past it an event goes to the outbox, or is dropped and counted.
    pub queue_capacity: usize,
    /// Most calls to adam-treasury at once.
    pub concurrency: usize,
    /// The first wait before a retry.
    pub initial_backoff: Duration,
    /// The longest wait before a retry.
    pub max_backoff: Duration,
    /// The longest a stop waits for the queue to empty.
    pub flush_timeout: Duration,
    /// Send cache writes as their own meter, [`METER_CACHE_WRITE`], and leave them out of the input. Off by default:
    /// adam-treasury refuses a whole batch that holds a meter its price book lacks, so the switch goes on only once the
    /// book prices the meter. Off, cache writes stay inside `tokens.input`.
    pub cache_write_meter: bool,
}

impl Default for DebitSettings {
    fn default() -> Self {
        Self {
            queue_capacity: 10_000,
            concurrency: 4,
            initial_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(60),
            flush_timeout: Duration::from_secs(20),
            cache_write_meter: false,
        }
    }
}

/// What a debit is made from: the facts of one metered call. The usage record carries exactly these (and more), so the
/// live debit takes them from a [`UsageEvent`] and the reconciler (ADR-AG-0008) from the record it reads back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Call<'a> {
    /// The call's `event_id`.
    pub event_id: &'a str,
    /// The account that pays.
    pub account_id: &'a str,
    /// The project the call was made in, and who made it there. Without one the payer made the call.
    pub project: Option<&'a crate::usage::ProjectUse>,
    /// The catalogue's model id.
    pub model: &'a str,
    /// Input tokens, cached and written ones included.
    pub prompt_tokens: u64,
    /// Output tokens, reasoning included.
    pub completion_tokens: u64,
    /// Input tokens served from the provider's cache.
    pub cached_tokens: u64,
    /// Input tokens the provider wrote to its cache.
    pub cache_write_tokens: u64,
    /// The seconds of audio a transcription is billed, rounded up (0 for any other call).
    pub billed_seconds: u64,
    /// The characters of input a speech call is billed (0 for any other call).
    pub input_chars: u64,
    /// Whether the call is a live dictation session: its seconds are debited in blocks ([`audio_blocks`]), not as one event.
    pub streamed: bool,
    /// Whether the platform charges for the call. A call with [`Billing::NoCharge`] has no batch, whoever asks for one: the
    /// live debit and the reconciler both go through [`Batch::for_call`].
    pub billing: crate::catalogue::Billing,
}

impl UsageEvent {
    /// The facts a debit is made from.
    #[must_use]
    pub fn call(&self) -> Call<'_> {
        Call {
            event_id: &self.event_id,
            account_id: &self.account_id,
            project: self.project.as_ref(),
            model: &self.model,
            prompt_tokens: self.prompt_tokens,
            completion_tokens: self.completion_tokens,
            cached_tokens: self.cached_tokens,
            cache_write_tokens: self.cache_write_tokens,
            billed_seconds: self.billed_seconds.unwrap_or(0),
            input_chars: self.input_chars.unwrap_or(0),
            streamed: self.is_stream(),
            billing: self.billing,
        }
    }
}

/// One meter of a [`Batch`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Meter {
    /// The call's `event_id` and the meter's suffix (`:input`, `:cached`, `:cache_write`, `:output`).
    pub event_id: String,
    /// The meter's name in the price book.
    pub meter: String,
    /// How many tokens. Positive.
    pub quantity: i64,
}

/// The budget of a [`Batch`]: the project's id, and its currency.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchBudget {
    /// The project.
    pub id: String,
    /// The currency of its limits.
    pub currency: String,
}

/// Who a debit names: the payer, the person who spent, and the project's budget if there is one. The one place that reads them
/// from a call, for a whole call and for a block of a live session.
fn parties(
    account_id: &str,
    project: Option<&crate::usage::ProjectUse>,
) -> (String, String, Option<BatchBudget>) {
    match project {
        None => (account_id.to_owned(), account_id.to_owned(), None),
        Some(project) => (
            account_id.to_owned(),
            project.member_id.clone(),
            Some(BatchBudget {
                id: project.project_id.clone(),
                currency: project.currency.clone(),
            }),
        ),
    }
}

/// The debit of one metered call, as it is sent: who pays, the model, and the token counts with their event ids. No
/// prompt, no answer, no price. The queue holds it, and the outbox holds it as JSON.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Batch {
    /// The call's `event_id`.
    pub event_id: String,
    /// The account that pays.
    pub owner: String,
    /// The person the use is booked to.
    pub member: String,
    /// The project's budget it is spent on, when the call was made in a project. An entry of the outbox written before
    /// projects has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<BatchBudget>,
    /// The catalogue's model id.
    pub model: String,
    /// When the call was metered: the price book in force then rates it.
    pub occurred_at: DateTime<Utc>,
    /// The meters used, none with a zero quantity. A transcription has `audio.seconds` alone, a speech call `tts.characters`.
    pub meters: Vec<Meter>,
}

impl Batch {
    /// The batch of one metered call, or `None` when it used nothing. Cache writes stay inside the input: the batch
    /// before the cache-write meter.
    #[must_use]
    pub fn of(event: &UsageEvent, occurred_at: DateTime<Utc>) -> Option<Self> {
        Self::with_cache_write_meter(event, occurred_at, false)
    }

    /// The batch of one metered call, or `None` when it used nothing. With `cache_write_meter`, the tokens the provider
    /// wrote to its cache are their own meter, [`METER_CACHE_WRITE`] (none when there are no writes), and the fresh input
    /// is the prompt less the cached and the written tokens, never below zero.
    #[must_use]
    pub fn with_cache_write_meter(
        event: &UsageEvent,
        occurred_at: DateTime<Utc>,
        cache_write_meter: bool,
    ) -> Option<Self> {
        Self::for_call(&event.call(), occurred_at, cache_write_meter)
    }

    /// The batch of one metered call, from its [`Call`]. The one place a call becomes a batch: the live debit
    /// ([`DebitQueue::submit`]) and the reconciler (`crate::reconcile`, ADR-AG-0008) both build theirs here, so the two
    /// cannot drift in the meters, the event ids or the quantities.
    #[must_use]
    pub fn for_call(
        call: &Call<'_>,
        occurred_at: DateTime<Utc>,
        cache_write_meter: bool,
    ) -> Option<Self> {
        // The one place where a call that costs nothing becomes no debit, for the live queue and for the reconciler alike.
        if call.billing == crate::catalogue::Billing::NoCharge {
            return None;
        }
        let written = if cache_write_meter {
            call.cache_write_tokens
        } else {
            0
        };
        let fresh = call
            .prompt_tokens
            .saturating_sub(call.cached_tokens)
            .saturating_sub(written);
        // A file's audio is one `audio.seconds` event; a live session's is one for each block of its seconds, the very events
        // the session put on the queue while it ran (`AudioBlock::meter`), so a replay of the record repeats them exactly.
        let audio: Vec<Meter> = if call.streamed {
            audio_blocks(call.billed_seconds)
                .into_iter()
                .map(|block| block.meter(call.event_id))
                .collect()
        } else {
            vec![Meter {
                event_id: format!("{}:seconds", call.event_id),
                meter: METER_AUDIO_SECONDS.to_owned(),
                quantity: i64::try_from(call.billed_seconds).unwrap_or(i64::MAX),
            }]
        };
        let mut meters: Vec<Meter> = [
            (METER_INPUT, "input", fresh),
            (METER_CACHED, "cached", call.cached_tokens),
            (METER_CACHE_WRITE, "cache_write", written),
            (METER_OUTPUT, "output", call.completion_tokens),
        ]
        .into_iter()
        .filter(|(_, _, quantity)| *quantity > 0)
        .map(|(meter, suffix, quantity)| Meter {
            event_id: format!("{}:{suffix}", call.event_id),
            meter: meter.to_owned(),
            quantity: i64::try_from(quantity).unwrap_or(i64::MAX),
        })
        .collect();
        if call.billed_seconds > 0 {
            meters.extend(audio);
        }
        if call.input_chars > 0 {
            meters.push(Meter {
                event_id: format!("{}:characters", call.event_id),
                meter: METER_TTS_CHARACTERS.to_owned(),
                quantity: i64::try_from(call.input_chars).unwrap_or(i64::MAX),
            });
        }
        let (owner, member, budget) = parties(call.account_id, call.project);
        (!meters.is_empty()).then(|| Self {
            event_id: call.event_id.to_owned(),
            owner,
            member,
            budget,
            model: call.model.to_owned(),
            occurred_at,
            meters,
        })
    }

    /// The raw usage events adam-treasury is sent.
    #[must_use]
    pub fn usage(&self) -> Vec<MeteredUsage> {
        self.meters
            .iter()
            .map(|m| MeteredUsage {
                event_id: m.event_id.clone(),
                owner: self.owner.clone(),
                member: self.member.clone(),
                budget: self.budget.as_ref().map(|budget| BudgetSpend {
                    budget: budget.id.clone(),
                    currency: budget.currency.clone(),
                }),
                meter: m.meter.clone(),
                quantity: m.quantity,
                dimensions: vec![(DIMENSION_MODEL.to_owned(), self.model.clone())],
                occurred_at: self.occurred_at,
            })
            .collect()
    }

    /// Who the batch is sent as: the payer's and the spender's stamp, for a headers-mode adam-treasury.
    #[must_use]
    pub fn caller(&self) -> Caller {
        Caller::Edge(Stamp {
            owner: self.owner.clone(),
            subject: self.member.clone(),
        })
    }
}

/// The seconds of one debit block of a live dictation session.
pub const AUDIO_BLOCK_SECONDS: u64 = 60;

/// One block of a live dictation session's audio: a full minute while it runs, then the rest at the end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioBlock {
    /// The block's number, from 0.
    pub index: u64,
    /// Its seconds: [`AUDIO_BLOCK_SECONDS`], or less for the last block.
    pub seconds: u64,
}

impl AudioBlock {
    /// The meter of this block of the call `event_id`: `audio.seconds`, with the event id `<event_id>:seconds:<index>`.
    #[must_use]
    pub fn meter(self, event_id: &str) -> Meter {
        Meter {
            event_id: format!("{event_id}:seconds:{}", self.index),
            meter: METER_AUDIO_SECONDS.to_owned(),
            quantity: i64::try_from(self.seconds).unwrap_or(i64::MAX),
        }
    }
}

/// The blocks that make `billed_seconds`: whole minutes, then the rest. The session puts them on the queue as it goes (a minute
/// when it is complete, the rest at the end) and the reconciler derives them from the record's `billed_seconds`, so both
/// give the same event ids and quantities.
#[must_use]
pub fn audio_blocks(billed_seconds: u64) -> Vec<AudioBlock> {
    let full = billed_seconds / AUDIO_BLOCK_SECONDS;
    let rest = billed_seconds % AUDIO_BLOCK_SECONDS;
    (0..full)
        .map(|index| AudioBlock {
            index,
            seconds: AUDIO_BLOCK_SECONDS,
        })
        .chain((rest > 0).then_some(AudioBlock {
            index: full,
            seconds: rest,
        }))
        .collect()
}

/// The raw usage events of one metered call, none with a zero quantity. Empty when the call used nothing.
#[must_use]
pub fn metered(event: &UsageEvent, occurred_at: DateTime<Utc>) -> Vec<MeteredUsage> {
    Batch::of(event, occurred_at)
        .map(|batch| batch.usage())
        .unwrap_or_default()
}

/// The bounded queue and its workers. Cheap to clone.
#[derive(Clone)]
pub struct DebitQueue {
    sender: mpsc::Sender<Batch>,
    pending: Arc<AtomicUsize>,
    telemetry: Telemetry,
    flush_timeout: Duration,
    cache_write_meter: bool,
    outbox: Option<Outbox>,
    /// Writes to the outbox of full-queue drops still running.
    spills: Arc<Semaphore>,
    /// Set by a stop: what is queued goes to the outbox, and a worker waiting to retry moves its debit there.
    stop: Arc<watch::Sender<bool>>,
}

impl std::fmt::Debug for DebitQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DebitQueue")
            .field("pending", &self.pending.load(Ordering::SeqCst))
            .field("outbox", &self.outbox.is_some())
            .finish_non_exhaustive()
    }
}

/// What a worker and the dispatcher share.
#[derive(Clone)]
struct Shared {
    billing: Arc<dyn Billing>,
    telemetry: Telemetry,
    settings: DebitSettings,
    outbox: Option<Outbox>,
    pending: Arc<AtomicUsize>,
}

impl Shared {
    /// One debit left the queue: it was sent, or moved to the outbox, or dropped.
    fn done(&self) {
        self.pending.fetch_sub(1, Ordering::SeqCst);
        self.telemetry.debit_pending(-1);
    }
}

impl DebitQueue {
    /// Start the workers on the current runtime, without an outbox: a debit that leaves the queue unsent is dropped.
    #[must_use]
    pub fn spawn(billing: Arc<dyn Billing>, settings: DebitSettings, telemetry: Telemetry) -> Self {
        Self::spawn_with_outbox(billing, settings, telemetry, None)
    }

    /// Start the workers on the current runtime. With an `outbox`, a debit that leaves the queue unsent goes there
    /// (ADR-AG-0003).
    #[must_use]
    pub fn spawn_with_outbox(
        billing: Arc<dyn Billing>,
        settings: DebitSettings,
        telemetry: Telemetry,
        outbox: Option<Outbox>,
    ) -> Self {
        let (sender, mut receiver) = mpsc::channel::<Batch>(settings.queue_capacity.max(1));
        let (stop, _) = watch::channel(false);
        let stop = Arc::new(stop);
        let pending = Arc::new(AtomicUsize::new(0));
        let queue = Self {
            sender,
            pending: pending.clone(),
            telemetry: telemetry.clone(),
            flush_timeout: settings.flush_timeout,
            cache_write_meter: settings.cache_write_meter,
            outbox: outbox.clone(),
            spills: Arc::new(Semaphore::new(SPILLS)),
            stop: stop.clone(),
        };
        let shared = Shared {
            billing,
            telemetry,
            settings,
            outbox,
            pending,
        };
        let permits = Arc::new(Semaphore::new(settings.concurrency.max(1)));
        let mut stopping = stop.subscribe();
        tokio::spawn(async move {
            // A permit first, then a job: a job waits in the bounded channel, never in a worker's hand, so the capacity
            // is the number waiting and the concurrency the number being sent.
            loop {
                let permit = tokio::select! {
                    biased;
                    _ = stopping.wait_for(|stopped| *stopped) => break,
                    permit = permits.clone().acquire_owned() => match permit {
                        Ok(permit) => permit,
                        Err(_) => break,
                    },
                };
                let batch = tokio::select! {
                    biased;
                    _ = stopping.wait_for(|stopped| *stopped) => break,
                    batch = receiver.recv() => match batch {
                        Some(batch) => batch,
                        None => break,
                    },
                };
                let (shared, stopping) = (shared.clone(), stopping.clone());
                tokio::spawn(async move {
                    send(&shared, batch, stopping).await;
                    shared.done();
                    drop(permit);
                });
            }
            // A stop: nothing more is taken, and what is still queued goes to the outbox.
            receiver.close();
            let mut left = Vec::new();
            while let Ok(batch) = receiver.try_recv() {
                left.push(batch);
            }
            futures_util::stream::iter(left)
                .for_each_concurrent(STOP_SPILLS, |batch| {
                    let shared = shared.clone();
                    async move {
                        spill_or_drop(
                            &shared.outbox,
                            &shared.telemetry,
                            batch,
                            Reason::Stopped,
                            None,
                        )
                        .await;
                        shared.done();
                    }
                })
                .await;
        });
        queue
    }

    /// Queue the debit of one metered call. Never waits and never fails the caller: a full queue sends the debit to the
    /// outbox, off the answer's path, or drops it, counts it and logs its id.
    pub fn submit(&self, event: &UsageEvent) {
        // `occurredAt` is the record's own (ADR-AG-0008): the reconciler sends the same instant again.
        let Some(batch) =
            Batch::with_cache_write_meter(event, event.occurred_at, self.cache_write_meter)
        else {
            return;
        };
        self.enqueue(batch);
    }

    /// Queue the debit of one block of a live dictation session's audio, as [`DebitQueue::submit`] queues a call's. Its
    /// `occurredAt` is the session's, like every block's and the record's, so a replay repeats it.
    pub fn submit_block(&self, event: &UsageEvent, block: AudioBlock) {
        if event.billing == crate::catalogue::Billing::NoCharge {
            return;
        }
        let meter = block.meter(&event.event_id);
        let (owner, member, budget) = parties(&event.account_id, event.project.as_ref());
        self.enqueue(Batch {
            event_id: meter.event_id.clone(),
            owner,
            member,
            budget,
            model: event.model.clone(),
            occurred_at: event.occurred_at,
            meters: vec![meter],
        });
    }

    fn enqueue(&self, batch: Batch) {
        self.pending.fetch_add(1, Ordering::SeqCst);
        self.telemetry.debit_pending(1);
        if let Err(error) = self.sender.try_send(batch) {
            self.pending.fetch_sub(1, Ordering::SeqCst);
            self.telemetry.debit_pending(-1);
            let (batch, reason) = match error {
                mpsc::error::TrySendError::Full(batch) => (batch, Reason::Dropped),
                mpsc::error::TrySendError::Closed(batch) => (batch, Reason::Stopped),
            };
            match (&self.outbox, self.spills.clone().try_acquire_owned()) {
                (Some(outbox), Ok(permit)) => {
                    let (outbox, telemetry) = (outbox.clone(), self.telemetry.clone());
                    tokio::spawn(async move {
                        spill_or_drop(&Some(outbox), &telemetry, batch, reason, None).await;
                        drop(permit);
                    });
                }
                _ => drop_debit(&self.telemetry, &batch.event_id, reason),
            }
        }
    }

    /// How many debits wait or are being sent.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.pending.load(Ordering::SeqCst)
    }

    /// For a stop: wait until the queue is empty, up to the flush timeout; then move what is left to the outbox (or drop
    /// it, counted, when there is none), for up to five seconds more. After it the queue takes no more: a later debit goes
    /// straight to the outbox.
    pub async fn flush(&self) {
        let deadline = tokio::time::Instant::now() + self.flush_timeout;
        while self.pending() > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.stop.send_replace(true);
        let deadline = tokio::time::Instant::now() + STOP_SPILL_TIMEOUT;
        while (self.pending() > 0 || self.spills.available_permits() < SPILLS)
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let left = self.pending();
        if left > 0 {
            tracing::error!(
                "the gateway stopped with {left} debits neither sent nor in the outbox; they are in the usage log"
            );
        }
    }
}

/// Count and log a debit that is given up without the outbox.
fn drop_debit(telemetry: &Telemetry, event_id: &str, reason: Reason) {
    telemetry.debit_outcome("dropped");
    let why = match reason {
        Reason::Dropped => "the debit queue is full",
        Reason::Stopped => "the gateway is stopping",
        Reason::Refused => "adam-treasury refused it",
    };
    tracing::error!(
        event_id = %event_id,
        reason = why,
        "a debit was dropped and the outbox did not take it; it is in the usage log and adam-treasury takes it once by its id"
    );
}

/// Move a debit to the outbox, or, when there is none or it does not answer, drop it (counted and logged).
async fn spill_or_drop(
    outbox: &Option<Outbox>,
    telemetry: &Telemetry,
    batch: Batch,
    reason: Reason,
    rule: Option<String>,
) {
    let event_id = batch.event_id.clone();
    let kept = match outbox {
        Some(outbox) => outbox.spill(telemetry, batch, reason, rule).await,
        None => false,
    };
    if !kept {
        drop_debit(telemetry, &event_id, reason);
    }
}

/// Send one batch until adam-treasury answers: retry what may succeed; move to the outbox what it refuses, and what a
/// stop catches waiting.
async fn send(shared: &Shared, batch: Batch, mut stopping: watch::Receiver<bool>) {
    let who = batch.caller();
    let events = batch.usage();
    let mut backoff = shared.settings.initial_backoff;
    loop {
        match shared.billing.record_usage(&who, &events).await {
            Ok(recorded) => {
                shared.telemetry.debit_outcome(
                    if recorded.accepted == 0 && recorded.replayed > 0 {
                        "replayed"
                    } else {
                        "recorded"
                    },
                );
                return;
            }
            Err(error) if error.class() == ErrorClass::Unavailable => {
                shared.telemetry.debit_retry();
                tracing::warn!(
                    event_id = %batch.event_id,
                    class = error.word(),
                    "adam-treasury did not take a debit; it is sent again"
                );
                let stopped = tokio::select! {
                    biased;
                    _ = stopping.wait_for(|stopped| *stopped) => true,
                    () = tokio::time::sleep(with_jitter(backoff, &batch.event_id)) => false,
                };
                if stopped {
                    spill_or_drop(
                        &shared.outbox,
                        &shared.telemetry,
                        batch,
                        Reason::Stopped,
                        None,
                    )
                    .await;
                    return;
                }
                backoff = (backoff * 2).min(shared.settings.max_backoff);
            }
            Err(error) => {
                shared.telemetry.debit_outcome("refused");
                let rule = error.rule().map(str::to_owned);
                let kept = match &shared.outbox {
                    Some(outbox) => {
                        outbox
                            .spill(
                                &shared.telemetry,
                                batch.clone(),
                                Reason::Refused,
                                rule.clone(),
                            )
                            .await
                    }
                    None => false,
                };
                if kept {
                    tracing::error!(
                        event_id = %batch.event_id,
                        class = error.word(),
                        rule = rule.as_deref().unwrap_or(""),
                        "adam-treasury refused a debit; it waits in the outbox: check the price book and the account"
                    );
                } else {
                    tracing::error!(
                        event_id = %batch.event_id,
                        class = error.word(),
                        rule = rule.as_deref().unwrap_or(""),
                        "adam-treasury refused a debit and it is not sent again: check the price book and adam-treasury's auth.mode; the usage log holds the event"
                    );
                }
                return;
            }
        }
    }
}

/// `backoff` plus up to a quarter of it, from the event id, so many events that failed together do not all come back
/// together.
pub(crate) fn with_jitter(backoff: Duration, event_id: &str) -> Duration {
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
        // A session's seconds went to the queue block by block while it ran: its record only completes the log.
        if !event.is_stream() {
            self.queue.submit(&event);
        }
        self.inner.record(event).await
    }

    fn debits(&self) -> bool {
        true
    }

    fn debit_block(&self, event: &UsageEvent, block: AudioBlock) {
        self.queue.submit_block(event, block);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sessions_seconds_are_whole_minutes_then_the_rest_with_distinct_ids() {
        let seconds = |n| {
            audio_blocks(n)
                .iter()
                .map(|b| b.seconds)
                .collect::<Vec<_>>()
        };
        assert!(seconds(0).is_empty());
        assert_eq!(seconds(59), [59]);
        assert_eq!(seconds(60), [60]);
        assert_eq!(seconds(131), [60, 60, 11]);
        let ids: Vec<_> = audio_blocks(131)
            .into_iter()
            .map(|b| b.meter("e").event_id)
            .collect();
        assert_eq!(ids, ["e:seconds:0", "e:seconds:1", "e:seconds:2"]);
    }

    fn event(prompt: u64, cached: u64, completion: u64) -> UsageEvent {
        UsageEvent {
            billing: crate::catalogue::Billing::Priced,
            account_id: "u1".into(),
            model: "m".into(),
            azp: None,
            thread_id: None,
            message_id: None,
            project: None,
            event_id: "e1".into(),
            occurred_at: Utc::now(),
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
            audio_ms: None,
            billed_seconds: None,
            upstream_audio_ms: None,
            segments: None,
            first_partial_ms: None,
            input_chars: None,
            audio_bytes: None,
            voice: None,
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

    fn written(prompt: u64, cached: u64, writes: u64, completion: u64) -> UsageEvent {
        UsageEvent {
            billing: crate::catalogue::Billing::Priced,
            cache_write_tokens: writes,
            ..event(prompt, cached, completion)
        }
    }

    fn shown(batch: &Batch) -> Vec<(&str, &str, i64)> {
        batch
            .meters
            .iter()
            .map(|m| (m.event_id.as_str(), m.meter.as_str(), m.quantity))
            .collect()
    }

    #[test]
    fn with_the_switch_off_cache_writes_stay_inside_the_input() {
        let call = written(1000, 400, 150, 64);
        let off = Batch::of(&call, Utc::now()).unwrap();
        assert_eq!(
            shown(&off),
            [
                ("e1:input", "tokens.input", 600),
                ("e1:cached", "tokens.cached", 400),
                ("e1:output", "tokens.output", 64)
            ]
        );
        let explicit = Batch::with_cache_write_meter(&call, off.occurred_at, false).unwrap();
        assert_eq!(off, explicit);
        assert!(!DebitSettings::default().cache_write_meter);
    }

    #[test]
    fn with_the_switch_on_cache_writes_are_their_own_meter_and_leave_the_input() {
        let batch =
            Batch::with_cache_write_meter(&written(1000, 400, 150, 64), Utc::now(), true).unwrap();
        assert_eq!(
            shown(&batch),
            [
                ("e1:input", "tokens.input", 450),
                ("e1:cached", "tokens.cached", 400),
                ("e1:cache_write", "tokens.cache_write", 150),
                ("e1:output", "tokens.output", 64)
            ]
        );
        let usage = batch.usage();
        assert!(
            usage
                .iter()
                .all(|e| e.dimensions == [("model".to_owned(), "m".to_owned())])
        );
    }

    #[test]
    fn with_the_switch_on_and_no_writes_there_is_no_cache_write_tuple() {
        let batch =
            Batch::with_cache_write_meter(&written(1000, 400, 0, 64), Utc::now(), true).unwrap();
        assert!(
            batch.meters.iter().all(|m| m.meter != METER_CACHE_WRITE),
            "{batch:?}"
        );
        assert_eq!(batch.meters.len(), 3);
    }

    #[test]
    fn with_the_switch_on_the_input_is_never_below_zero() {
        let batch =
            Batch::with_cache_write_meter(&written(100, 80, 50, 0), Utc::now(), true).unwrap();
        assert!(
            batch.meters.iter().all(|m| m.meter != METER_INPUT),
            "{batch:?}"
        );
        let only =
            Batch::with_cache_write_meter(&written(100, 0, 100, 0), Utc::now(), true).unwrap();
        assert_eq!(
            shown(&only),
            [("e1:cache_write", "tokens.cache_write", 100)]
        );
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

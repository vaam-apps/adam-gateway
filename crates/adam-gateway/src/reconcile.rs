//! The debit reconciler (ADR-AG-0008): `adam-gateway reconcile`, a daily job that finds the debits the live path lost.
//!
//! The live debit is at-least-once with an outbox, but a crash, a full queue with no Redis, or an expired outbox entry can
//! still lose one. The usage record of every metered call is archived by the collector, so the archive is the other
//! witness. The reconciler **compares by resending**: for each usage record in its window it builds that call's debit
//! batch with [`Batch::for_call`], the function the live debit uses, with the same event ids and the record's own
//! `occurredAt`, and sends it to adam-treasury's `recordRawUsage` as the live worker does. adam-treasury takes an event
//! once by its id and day, so an event it already has answers `replayed` and charges nothing, and an event it lacks is
//! `accepted`: that is the lost debit, now booked, and its `event_id` is logged.
//!
//! * **The source.** The collector's `awss3` exporter writes gzip OTLP JSON: `resourceLogs[].scopeLogs[].logRecords[]`.
//!   The key is `{prefix}/{partition}/{filePrefix}logs_{random}.json.gz`, the partition being `s3_partition_format` (the
//!   default here is `year=%Y/month=%m/day=%d/hour=%H`; the exporter's own adds `/minute=%M`) in `s3_partition_timezone`
//!   (default here: `UTC`), taken when the object is *written*, not when the call happened. So the objects of a
//!   window are the ones under the partition days from the window's start to now ([`Partition::day_prefixes`]).
//! * **The window.** From `now - lookbackDays` to `now - settleMinutes` ([`Window`]). The near end leaves the live debit
//!   its time (queue, retries, a stop's flush). The far end must stay below the intake window, the age past which
//!   adam-treasury no longer takes an event ([`check_bounds`]).
//! * **What is metered.** The live path writes a usage record only for a 2xx answer that came with a usage count, and
//!   debits it unless it used nothing (`Recorder::finish` in `api.rs`, [`Batch::for_call`]). A provider error and a cut
//!   stream leave no record. The reconciler asks the same function, so a record that would build no batch is skipped, and a
//!   log record that is not a usage record is never read further. The cache-write meter is the debit's own switch.
//! * **`occurredAt`.** A record carries the debit's `occurred_at` attribute. A record written before it existed
//!   does not: the reconciler falls back to the log record's time, which is taken a moment later than the debit's. That is
//!   the same instant to the second but not the nanosecond, and adam-treasury's once-only is by event id *and UTC day*,
//!   so a fallback time within [`MIDNIGHT_GUARD_SECS`] of a UTC midnight could land on the other day: such a record is
//!   skipped and counted (`ambiguous`), never sent.
//! * **No prompt.** Only the attributes of a usage record are read, never a body, and the log lines carry event ids.
//! * **No Redis, no outbox, no provider key.** It reads S3 and calls adam-treasury, nothing else.

use std::collections::{BTreeSet, HashSet};
use std::time::Duration;

use adam_billing::{Billing, BillingError, ErrorClass};
use chrono::{
    DateTime, Days, FixedOffset, NaiveDate, TimeDelta, TimeZone as _, Timelike as _, Utc,
};
use futures_util::StreamExt as _;
use serde_json::Value;

use crate::debit::{Batch, Call};
use crate::s3::ObjectSource;
use crate::telemetry::Telemetry;
use crate::usage::{OCCURRED_AT_ATTRIBUTE, USAGE_EVENT_NAME};

/// `reconcile.lookbackDays`: how far back the window reaches.
pub const DEFAULT_LOOKBACK_DAYS: u64 = 3;
/// `reconcile.settleMinutes`: records younger than this are left to the live debit.
pub const DEFAULT_SETTLE_MINUTES: u64 = 120;
/// `reconcile.intakeWindowDays`: the age, in days, past which adam-treasury no longer takes a usage event in. The reconciler
/// sends events up to `lookbackDays` old, so `lookbackDays` must stay below it.
pub const DEFAULT_INTAKE_WINDOW_DAYS: u64 = 7;
/// The default `s3_partition_format`: hourly, with no minute directory. The collector's own default adds `/minute=%M`, so
/// set `partitionFormat` when the exporter keeps it.
pub const DEFAULT_PARTITION_FORMAT: &str = "year=%Y/month=%m/day=%d/hour=%H";
/// A record whose only time is the log's (no `occurred_at` attribute) is not sent this close to a UTC midnight.
pub const MIDNIGHT_GUARD_SECS: u32 = 10;

/// Why a run cannot start.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ReconcileError {
    /// The far end of the window reaches the age at which adam-treasury refuses events.
    #[error(
        "reconcile.lookbackDays ({lookback}) must be below reconcile.intakeWindowDays ({intake}): adam-treasury no longer takes an event older than its intake window"
    )]
    LookbackNotBelowIntake {
        /// The setting.
        lookback: u64,
        /// The intake window.
        intake: u64,
    },
    /// The near end is not before the far end.
    #[error(
        "reconcile.settleMinutes ({settle}) must be below reconcile.lookbackDays in minutes ({lookback_minutes}): the window would be empty"
    )]
    EmptyWindow {
        /// The setting.
        settle: u64,
        /// The look-back, in minutes.
        lookback_minutes: u64,
    },
}

/// The rules of the three numbers, in one place so the file's rules and the run apply the same ones.
///
/// # Errors
/// [`ReconcileError`] when the look-back is at or above the intake window, or the settle time leaves no window.
pub fn check_bounds(
    lookback_days: u64,
    settle_minutes: u64,
    intake_window_days: u64,
) -> Result<(), ReconcileError> {
    if lookback_days >= intake_window_days {
        return Err(ReconcileError::LookbackNotBelowIntake {
            lookback: lookback_days,
            intake: intake_window_days,
        });
    }
    let lookback_minutes = lookback_days.saturating_mul(24 * 60);
    if settle_minutes >= lookback_minutes {
        return Err(ReconcileError::EmptyWindow {
            settle: settle_minutes,
            lookback_minutes,
        });
    }
    Ok(())
}

/// The span of time whose records are reconciled: `from <= time < to`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    /// The far end: `now - lookbackDays`.
    pub from: DateTime<Utc>,
    /// The near end: `now - settleMinutes`.
    pub to: DateTime<Utc>,
}

impl Window {
    /// The window of a run that starts at `now`.
    ///
    /// # Errors
    /// [`ReconcileError`] as [`check_bounds`].
    pub fn new(
        now: DateTime<Utc>,
        lookback_days: u64,
        settle_minutes: u64,
        intake_window_days: u64,
    ) -> Result<Self, ReconcileError> {
        check_bounds(lookback_days, settle_minutes, intake_window_days)?;
        let days = i64::try_from(lookback_days).unwrap_or(i64::MAX);
        let minutes = i64::try_from(settle_minutes).unwrap_or(i64::MAX);
        Ok(Self {
            from: now - TimeDelta::days(days),
            to: now - TimeDelta::minutes(minutes),
        })
    }

    /// Whether a record of this time is in the window.
    #[must_use]
    pub fn contains(&self, time: DateTime<Utc>) -> bool {
        self.from <= time && time < self.to
    }
}

/// How the collector lays its objects out, as the `awss3` exporter's settings name it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Partition {
    /// The key prefix: the exporter's `s3_base_prefix` and `s3_prefix` joined with `/`. May be empty.
    pub prefix: String,
    /// The exporter's `s3_partition_format` (strftime).
    pub format: String,
    /// The exporter's `s3_partition_timezone`, as a fixed offset (`UTC` is zero).
    pub offset: FixedOffset,
    /// The exporter's `file_prefix`: the object's name starts with it, then `logs_`.
    pub file_prefix: String,
}

/// The directives that name a date and nothing finer: a directory made only of these is a day (or a coarser) partition.
const DATE_DIRECTIVES: &str = "YymdjbBheaAuwUWVGgCFD%";

impl Partition {
    /// Whether `format` is a strftime format chrono can write.
    ///
    /// # Errors
    /// The reason, when it cannot.
    pub fn check_format(format: &str) -> Result<(), String> {
        use chrono::format::{Item, StrftimeItems};
        if format.is_empty() || format.starts_with('/') || format.ends_with('/') {
            return Err(
                "a path of directories, such as `year=%Y/month=%m/day=%d/hour=%H`".to_owned(),
            );
        }
        if StrftimeItems::new(format).any(|item| matches!(item, Item::Error)) {
            return Err("not a valid strftime format".to_owned());
        }
        Ok(())
    }

    /// `UTC`, `Z` or a fixed offset (`+01:00`). A named zone is not read: the collector's `s3_partition_timezone: UTC` is the
    /// setting to use, since a named zone moves with its clock changes.
    ///
    /// # Errors
    /// The reason, when it is none of them.
    pub fn parse_offset(text: &str) -> Result<FixedOffset, String> {
        let text = text.trim();
        if text.eq_ignore_ascii_case("utc") || text == "Z" {
            return FixedOffset::east_opt(0).ok_or_else(|| "UTC".to_owned());
        }
        let (sign, rest) = match text.as_bytes().first() {
            Some(b'+') => (1_i32, &text[1..]),
            Some(b'-') => (-1_i32, &text[1..]),
            _ => return Err("`UTC` or a fixed offset such as `+01:00`".to_owned()),
        };
        let (hours, minutes) = rest
            .split_once(':')
            .ok_or_else(|| "`UTC` or a fixed offset such as `+01:00`".to_owned())?;
        let hours: i32 = hours.parse().map_err(|_| "an offset in hours".to_owned())?;
        let minutes: i32 = minutes
            .parse()
            .map_err(|_| "an offset in minutes".to_owned())?;
        FixedOffset::east_opt(sign * (hours * 3600 + minutes * 60))
            .ok_or_else(|| "an offset within a day".to_owned())
    }

    /// The leading directories of the format that name a date and nothing finer, as one strftime format; empty when even
    /// the first directory is finer than a day.
    fn day_format(&self) -> String {
        let mut kept = Vec::new();
        for directory in self.format.split('/') {
            let mut chars = directory.chars();
            let mut date_only = true;
            while let Some(c) = chars.next() {
                if c == '%' {
                    match chars.next() {
                        Some(d) if DATE_DIRECTIVES.contains(d) => {}
                        _ => date_only = false,
                    }
                }
            }
            if !date_only {
                break;
            }
            kept.push(directory);
        }
        kept.join("/")
    }

    /// The key prefixes to list for a window: one per partition day from the window's start to `now`, in the exporter's
    /// timezone. An object is written after its records, so its partition is never before the window's start; and the
    /// exporter's batches end within the settle time, so none is later than `now`.
    #[must_use]
    pub fn day_prefixes(&self, window: &Window, now: DateTime<Utc>) -> Vec<String> {
        let day_format = self.day_format();
        let first = window.from.with_timezone(&self.offset).date_naive();
        let last = now.with_timezone(&self.offset).date_naive();
        let mut prefixes = BTreeSet::new();
        let mut day: NaiveDate = first;
        while day <= last {
            let directory = if day_format.is_empty() {
                String::new()
            } else {
                day.and_hms_opt(0, 0, 0)
                    .and_then(|midnight| self.offset.from_local_datetime(&midnight).single())
                    .map(|at| at.format(&day_format).to_string())
                    .unwrap_or_default()
            };
            let mut parts: Vec<&str> = Vec::new();
            if !self.prefix.is_empty() {
                parts.push(self.prefix.trim_matches('/'));
            }
            if !directory.is_empty() {
                parts.push(&directory);
            }
            let mut prefix = parts.join("/");
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefixes.insert(prefix);
            let Some(next) = day.checked_add_days(Days::new(1)) else {
                break;
            };
            day = next;
        }
        prefixes.into_iter().collect()
    }

    /// Whether an object key is a logs object of the exporter: its name is `{filePrefix}logs_...`.
    #[must_use]
    pub fn is_log_object(&self, key: &str) -> bool {
        let name = key.rsplit('/').next().unwrap_or(key);
        name.strip_prefix(self.file_prefix.as_str())
            .is_some_and(|rest| rest.starts_with("logs_"))
    }
}

/// One usage record, as read back from the archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsageRecord {
    /// The call's `event_id`.
    pub event_id: String,
    /// The account that paid.
    pub account_id: String,
    /// The shared project it was spent in, and who spent it there.
    pub project: Option<crate::usage::ProjectUse>,
    /// The catalogue's model id.
    pub model: String,
    /// Input tokens, cached and written ones included.
    pub prompt_tokens: u64,
    /// Output tokens.
    pub completion_tokens: u64,
    /// Input tokens served from the provider's cache.
    pub cached_tokens: u64,
    /// Input tokens written to the provider's cache.
    pub cache_write_tokens: u64,
    /// The seconds a transcription is billed: the record's `billed_seconds` attribute, 0 when it has none.
    pub billed_seconds: u64,
    /// The characters a speech call is billed: the record's `input_chars` attribute, 0 when it has none.
    pub input_chars: u64,
    /// Whether the record is a live dictation session's (it has `upstream_audio_ms`): its seconds are debited in blocks.
    pub streamed: bool,
    /// Whether the call was charged: a record with `billing: "none"` (a person's own model) is never debited. A record with no
    /// such attribute, which is every record written before it existed, is charged.
    pub billing: crate::catalogue::Billing,
    /// The debit's `occurredAt`: the record's `occurred_at` attribute.
    pub occurred_at: DateTime<Utc>,
    /// `true` when the record had no `occurred_at` and `occurred_at` is the log record's own time.
    pub time_from_log: bool,
}

impl UsageRecord {
    /// The facts the debit is made from.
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
            billed_seconds: self.billed_seconds,
            input_chars: self.input_chars,
            streamed: self.streamed,
            billing: self.billing,
        }
    }

    /// The debit batch of this call: the live debit's own function.
    #[must_use]
    pub fn batch(&self, cache_write_meter: bool) -> Option<Batch> {
        Batch::for_call(&self.call(), self.occurred_at, cache_write_meter)
    }
}

/// What a log record of the archive is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Read {
    /// A usage record.
    Usage(Box<UsageRecord>),
    /// Any other log record of the same stream: not read further.
    Other,
}

/// The archive's object is not OTLP JSON.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("an object is not OTLP JSON logs")]
pub struct NotOtlp;

fn attribute<'a>(record: &'a Value, name: &str) -> Option<&'a Value> {
    record
        .get("attributes")?
        .as_array()?
        .iter()
        .find(|a| a.get("key").and_then(Value::as_str) == Some(name))?
        .get("value")
}

fn text<'a>(record: &'a Value, name: &str) -> Option<&'a str> {
    attribute(record, name)?.get("stringValue")?.as_str()
}

/// An OTLP/JSON integer: a string (proto3 JSON writes an int64 as one) or a number.
fn whole(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn number(record: &Value, name: &str) -> Option<u64> {
    whole(attribute(record, name)?.get("intValue")?)
}

fn nanos(record: &Value, field: &str) -> Option<DateTime<Utc>> {
    let n = whole(record.get(field)?)?;
    if n == 0 {
        return None;
    }
    let secs = i64::try_from(n / 1_000_000_000).ok()?;
    DateTime::from_timestamp(secs, u32::try_from(n % 1_000_000_000).ok()?)
}

fn usage_record(record: &Value) -> Option<UsageRecord> {
    if let Some(name) = record.get("eventName").and_then(Value::as_str)
        && !name.is_empty()
        && name != USAGE_EVENT_NAME
    {
        return None;
    }
    let event_id = text(record, "event_id")?.to_owned();
    let account_id = text(record, "account_id")?.to_owned();
    let model = text(record, "model")?.to_owned();
    // All three or none. A record with some of them is not one the gateway writes: read as a person's own, it would be charged
    // past the project's limits.
    let project = match (
        text(record, "project_id"),
        text(record, "member_id"),
        text(record, "currency"),
    ) {
        (None, None, None) => None,
        (Some(project), Some(member), Some(currency)) => Some(crate::usage::ProjectUse {
            project_id: project.to_owned(),
            member_id: member.to_owned(),
            currency: currency.to_owned(),
        }),
        _ => {
            tracing::warn!(
                event_id,
                "a usage record names a part of a project: it is not sent again"
            );
            return None;
        }
    };
    let prompt_tokens = number(record, "prompt_tokens")?;
    let completion_tokens = number(record, "completion_tokens")?;
    let stamped = text(record, OCCURRED_AT_ATTRIBUTE)
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.with_timezone(&Utc));
    let logged = || nanos(record, "timeUnixNano").or_else(|| nanos(record, "observedTimeUnixNano"));
    let (occurred_at, time_from_log) = match stamped {
        Some(at) => (at, false),
        None => (logged()?, true),
    };
    Some(UsageRecord {
        event_id,
        account_id,
        project,
        model,
        prompt_tokens,
        completion_tokens,
        cached_tokens: number(record, "cached_tokens").unwrap_or(0),
        cache_write_tokens: number(record, "cache_write_tokens").unwrap_or(0),
        billed_seconds: number(record, "billed_seconds").unwrap_or(0),
        input_chars: number(record, "input_chars").unwrap_or(0),
        streamed: number(record, "upstream_audio_ms").is_some(),
        billing: if text(record, "billing") == Some("none") {
            crate::catalogue::Billing::NoCharge
        } else {
            crate::catalogue::Billing::Priced
        },
        occurred_at,
        time_from_log,
    })
}

/// Every log record of an object: one OTLP JSON document, or several one after another (a copy of the archive may join
/// them with newlines).
///
/// # Errors
/// [`NotOtlp`] when the bytes are not JSON documents.
pub fn read_records(object: &[u8]) -> Result<Vec<Read>, NotOtlp> {
    let mut reads = Vec::new();
    for document in serde_json::Deserializer::from_slice(object).into_iter::<Value>() {
        let document = document.map_err(|_| NotOtlp)?;
        let resources = document
            .get("resourceLogs")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        for resource in resources {
            for scope in resource
                .get("scopeLogs")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice)
            {
                for record in scope
                    .get("logRecords")
                    .and_then(Value::as_array)
                    .map_or(&[][..], Vec::as_slice)
                {
                    reads.push(
                        usage_record(record)
                            .map_or(Read::Other, |usage| Read::Usage(Box::new(usage))),
                    );
                }
            }
        }
    }
    Ok(reads)
}

/// How a run sends and retries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    /// The debit's cache-write meter switch (`budget.treasury.debit.cacheWriteMeter`).
    pub cache_write_meter: bool,
    /// Batches in flight at once.
    pub concurrency: usize,
    /// Tries of one batch while adam-treasury does not answer.
    pub attempts: u32,
    /// The wait before the second try; it doubles.
    pub backoff: Duration,
}

impl Options {
    /// The defaults, with the switch as the file has it.
    #[must_use]
    pub fn new(cache_write_meter: bool) -> Self {
        Self {
            cache_write_meter,
            concurrency: 8,
            attempts: 4,
            backoff: Duration::from_millis(500),
        }
    }
}

/// What a run did. Counts of events, except `batches` and the read counts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Objects read.
    pub objects: u64,
    /// Log records read (usage or not).
    pub log_records: u64,
    /// Log records that are not usage records.
    pub not_usage: u64,
    /// Usage records outside the window.
    pub outside_window: u64,
    /// Usage records the live path would not debit (they use nothing).
    pub unmetered: u64,
    /// Usage records with only the log's time, too near a UTC midnight to send ([`MIDNIGHT_GUARD_SECS`]).
    pub ambiguous: u64,
    /// Usage records seen before in this run (an archive may hold one twice).
    pub duplicates: u64,
    /// Batches sent (one per call).
    pub batches: u64,
    /// Events adam-treasury already had.
    pub replayed: u64,
    /// Events adam-treasury took in now: debits the live path lost.
    pub accepted: u64,
    /// Events of a batch adam-treasury refused (or answered with a word that is neither).
    pub refused: u64,
    /// Events of a batch adam-treasury did not answer after the tries.
    pub unreached: u64,
    /// Reads of the archive that failed: a listing, an object, an object that is not OTLP.
    pub s3_errors: u64,
}

impl Summary {
    /// Whether the run found anything to act on: a refusal, an unanswered batch or a failed read.
    #[must_use]
    pub fn failed(&self) -> bool {
        self.refused > 0 || self.unreached > 0 || self.s3_errors > 0
    }

    /// The process exit code: `0` when nothing failed, `1` otherwise. `accepted` alone is not a failure: the debit was lost
    /// and is now booked.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        u8::from(self.failed())
    }
}

/// The answers of one batch.
#[derive(Default)]
struct Tally {
    replayed: u64,
    accepted: Vec<String>,
    refused: u64,
    unreached: u64,
}

/// The idempotency-key prefix of a reconcile run: `adam-gateway:reconcile:{run date}:`, the date being the run's UTC day.
///
/// The key of a batch is this and its first event's id (ADR-AG-0008). Two things need it to differ from the live debit's
/// `adam-gateway:record-usage:{id}`, and from the key of another day's run:
///
/// * adam-treasury stores the first response of an Idempotency-Key for 24 hours and replays it, namespaced by the caller
///   (the Authorization header, or else the peer IP). A resend that shares a namespace with the live call (the same source
///   IP through SNAT, or a reused pod IP) would get the live call's stored `accepted` back and never reach the ledger. The
///   run would read that as a missed debit and the alert would fire falsely. With its own key, adam-treasury runs the
///   batch and the ledger answers per event: `replayed` for what it holds.
/// * The reconciler runs daily and resends the same call on each run, and a stored response lives 24 hours. A second run
///   less than 24 hours after the first, under the same key, would get the first run's stored answer. That answer was
///   right when it was given, but if it was `accepted` (the debit was lost and the first run booked it) the second run
///   would see `accepted` again and alert twice. The run's UTC date in the key gives each day's run its own key, so
///   every run is answered by the ledger.
///
/// The ledger takes an event once by its id and day whatever the key, so a different key never charges twice.
#[must_use]
pub fn key_prefix(run_date: NaiveDate) -> String {
    format!("adam-gateway:reconcile:{run_date}:")
}

async fn send(
    billing: &dyn Billing,
    key_prefix: &str,
    batch: &Batch,
    telemetry: &Telemetry,
    options: &Options,
) -> Tally {
    let who = batch.caller();
    let events = batch.usage();
    let total = events.len() as u64;
    let mut backoff = options.backoff;
    let mut tries = 0;
    let mut tally = Tally::default();
    loop {
        tries += 1;
        match billing.record_usage_keyed(&who, &events, key_prefix).await {
            Ok(recorded) => {
                if recorded.answers.len() == events.len() {
                    for answer in &recorded.answers {
                        match answer.answer.as_str() {
                            "accepted" => tally.accepted.push(answer.event_id.clone()),
                            "replayed" => tally.replayed += 1,
                            other => {
                                tally.refused += 1;
                                tracing::error!(
                                    event_id = %answer.event_id,
                                    "adam-treasury answered a reconciled event with `{}`, which is neither accepted nor replayed",
                                    other.chars().take(40).collect::<String>()
                                );
                            }
                        }
                    }
                } else {
                    // No per-event answers: the counts are all there is. An accepted event is then named by its batch.
                    tally.replayed += u64::from(recorded.replayed);
                    if recorded.accepted > 0 {
                        tally.accepted = events.iter().map(|e| e.event_id.clone()).collect();
                        tally
                            .accepted
                            .truncate(usize::try_from(recorded.accepted).unwrap_or(usize::MAX));
                    }
                }
                break;
            }
            Err(error) if error.class() == ErrorClass::Unavailable && tries < options.attempts => {
                tracing::warn!(event_id = %batch.event_id, class = error.word(), "adam-treasury did not answer a reconciled batch; it is sent again");
                tokio::time::sleep(backoff).await;
                backoff = backoff.saturating_mul(2);
            }
            Err(error) if error.class() == ErrorClass::Unavailable => {
                tally.unreached = total;
                tracing::error!(event_id = %batch.event_id, class = error.word(), "adam-treasury did not answer a reconciled batch after the tries; it is not reconciled");
                break;
            }
            Err(error) => {
                tally.refused = total;
                log_refusal(&batch.event_id, &error);
                break;
            }
        }
    }
    telemetry.reconcile_outcome("replayed", tally.replayed);
    telemetry.reconcile_outcome("accepted", tally.accepted.len() as u64);
    telemetry.reconcile_outcome("refused", tally.refused);
    tally
}

fn log_refusal(event_id: &str, error: &BillingError) {
    tracing::error!(
        event_id = %event_id,
        class = error.word(),
        rule = error.rule().unwrap_or(""),
        "adam-treasury refused a reconciled batch: check the price book and the account"
    );
}

/// One run: list the archive's objects of the window, read their usage records, and send each call's debit again.
///
/// A read that fails is counted and the run goes on with the next object, so one bad object hides nothing else; the exit
/// code says it failed.
///
/// # Errors
/// [`ReconcileError`] when the window's numbers are refused (nothing was read or sent).
#[allow(clippy::too_many_arguments)] // the window's three numbers are the file's, each its own
pub async fn run(
    now: DateTime<Utc>,
    lookback_days: u64,
    settle_minutes: u64,
    intake_window_days: u64,
    partition: &Partition,
    source: &dyn ObjectSource,
    billing: &dyn Billing,
    telemetry: &Telemetry,
    options: &Options,
) -> Result<Summary, ReconcileError> {
    let window = Window::new(now, lookback_days, settle_minutes, intake_window_days)?;
    let mut summary = Summary::default();
    let mut seen: HashSet<String> = HashSet::new();
    let key_prefix = key_prefix(now.date_naive());
    for prefix in partition.day_prefixes(&window, now) {
        let keys = match source.list(&prefix).await {
            Ok(keys) => keys,
            Err(error) => {
                summary.s3_errors += 1;
                tracing::error!("reading the archive: the listing of {prefix} failed: {error}");
                continue;
            }
        };
        for key in keys.into_iter().filter(|k| partition.is_log_object(k)) {
            let object = match source.get(&key).await {
                Ok(object) => object,
                Err(error) => {
                    summary.s3_errors += 1;
                    tracing::error!(
                        "reading the archive: the object {key} could not be read: {error}"
                    );
                    continue;
                }
            };
            summary.objects += 1;
            let Ok(reads) = read_records(&object) else {
                summary.s3_errors += 1;
                tracing::error!("reading the archive: the object {key} is not OTLP JSON logs");
                continue;
            };
            let mut batches = Vec::new();
            for read in reads {
                summary.log_records += 1;
                let Read::Usage(record) = read else {
                    summary.not_usage += 1;
                    continue;
                };
                if !window.contains(record.occurred_at) {
                    summary.outside_window += 1;
                    continue;
                }
                if record.time_from_log && near_midnight(record.occurred_at) {
                    summary.ambiguous += 1;
                    continue;
                }
                // The live debit's own rule of what is metered: no meters, no batch.
                let Some(batch) = record.batch(options.cache_write_meter) else {
                    summary.unmetered += 1;
                    continue;
                };
                if !seen.insert(record.event_id.clone()) {
                    summary.duplicates += 1;
                    continue;
                }
                batches.push(batch);
            }
            summary.batches += batches.len() as u64;
            let mut sent = futures_util::stream::iter(batches.iter())
                .map(|batch| send(billing, &key_prefix, batch, telemetry, options))
                .buffer_unordered(options.concurrency.max(1));
            while let Some(tally) = sent.next().await {
                summary.replayed += tally.replayed;
                summary.refused += tally.refused;
                summary.unreached += tally.unreached;
                summary.accepted += tally.accepted.len() as u64;
                for event_id in &tally.accepted {
                    tracing::warn!(event_id = %event_id, "reconcile: adam-treasury had not recorded this debit and took it in now");
                }
            }
        }
    }
    // One line, with the totals in its message: the log's field names are an allow-list (`telemetry::ALLOWED_FIELDS`).
    tracing::info!(
        "reconcile finished: window {} to {}: {} objects, {} log records, {} batches sent: {} replayed, {} accepted, {} refused, {} unreached, {} S3 read errors; skipped: {} not usage records, {} outside the window, {} unmetered, {} ambiguous, {} duplicates",
        window.from.to_rfc3339(),
        window.to.to_rfc3339(),
        summary.objects,
        summary.log_records,
        summary.batches,
        summary.replayed,
        summary.accepted,
        summary.refused,
        summary.unreached,
        summary.s3_errors,
        summary.not_usage,
        summary.outside_window,
        summary.unmetered,
        summary.ambiguous,
        summary.duplicates,
    );
    Ok(summary)
}

/// Whether a time is within [`MIDNIGHT_GUARD_SECS`] of a UTC midnight, either side.
fn near_midnight(time: DateTime<Utc>) -> bool {
    let secs = time.num_seconds_from_midnight();
    !(MIDNIGHT_GUARD_SECS..86_400 - MIDNIGHT_GUARD_SECS).contains(&secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debit::{METER_CACHE_WRITE, METER_INPUT};

    #[test]
    fn the_reconcile_key_prefix_has_the_run_date_and_the_live_prefix_is_unchanged() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 5).unwrap();
        assert_eq!(key_prefix(day), "adam-gateway:reconcile:2026-12-05:");
        let next = NaiveDate::from_ymd_opt(2026, 12, 6).unwrap();
        assert_ne!(
            key_prefix(day),
            key_prefix(next),
            "each day's run has its own key"
        );
        assert_eq!(
            adam_billing::LIVE_USAGE_KEY_PREFIX,
            "adam-gateway:record-usage:"
        );
    }
    use crate::usage::UsageEvent;
    use serde_json::json;

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn partition() -> Partition {
        Partition {
            prefix: "telemetry/usage".into(),
            format: DEFAULT_PARTITION_FORMAT.into(),
            offset: Partition::parse_offset("UTC").unwrap(),
            file_prefix: String::new(),
        }
    }

    fn event(prompt: u64, cached: u64, written: u64, completion: u64) -> UsageEvent {
        UsageEvent {
            billing: crate::catalogue::Billing::Priced,
            account_id: "u1".into(),
            model: "m".into(),
            azp: None,
            thread_id: None,
            message_id: None,
            project: None,
            event_id: "e1".into(),
            occurred_at: at("2026-12-04T10:00:00.123456789Z"),
            operation: "responses",
            provider: "p".into(),
            duration_ms: 1,
            first_token_ms: None,
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: prompt + completion,
            cached_tokens: cached,
            cache_write_tokens: written,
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

    /// The OTLP JSON of a usage event, as the collector's exporter writes the attributes the sink sets.
    pub(crate) fn otlp(event: &UsageEvent, stamped: bool) -> Value {
        let s = |k: &str, v: &str| json!({"key": k, "value": {"stringValue": v}});
        let i = |k: &str, v: u64| json!({"key": k, "value": {"intValue": v.to_string()}});
        let mut attributes = vec![
            s("account_id", &event.account_id),
            s("model", &event.model),
            s("event_id", &event.event_id),
            i("prompt_tokens", event.prompt_tokens),
            i("completion_tokens", event.completion_tokens),
            i("cached_tokens", event.cached_tokens),
        ];
        if event.cache_write_tokens > 0 {
            attributes.push(i("cache_write_tokens", event.cache_write_tokens));
        }
        if let Some(seconds) = event.billed_seconds {
            attributes.push(i("billed_seconds", seconds));
        }
        if let Some(chars) = event.input_chars {
            attributes.push(i("input_chars", chars));
        }
        if let Some(upstream) = event.upstream_audio_ms {
            attributes.push(i("upstream_audio_ms", upstream));
        }
        if stamped {
            attributes.push(s(
                OCCURRED_AT_ATTRIBUTE,
                &event
                    .occurred_at
                    .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
            ));
        }
        let nanos = event.occurred_at.timestamp_nanos_opt().unwrap().to_string();
        json!({
            "resourceLogs": [{"scopeLogs": [{"logRecords": [{
                "timeUnixNano": "0",
                "observedTimeUnixNano": nanos,
                "eventName": USAGE_EVENT_NAME,
                "attributes": attributes,
            }]}]}]
        })
    }

    #[test]
    fn the_window_is_lookback_days_back_to_settle_minutes_ago() {
        let now = at("2026-12-05T12:00:00Z");
        let window = Window::new(now, 3, 120, 7).unwrap();
        assert_eq!(window.from, at("2026-12-02T12:00:00Z"));
        assert_eq!(window.to, at("2026-12-05T10:00:00Z"));
        assert!(
            window.contains(at("2026-12-02T12:00:00Z")),
            "the far end is in"
        );
        assert!(!window.contains(at("2026-12-02T11:59:59Z")));
        assert!(window.contains(at("2026-12-05T09:59:59Z")));
        assert!(
            !window.contains(at("2026-12-05T10:00:00Z")),
            "the near end is out"
        );
        assert!(
            !window.contains(at("2026-12-05T11:00:00Z")),
            "younger than the settle time is ignored"
        );
    }

    #[test]
    fn a_lookback_at_or_above_the_intake_window_is_refused() {
        let now = at("2026-12-05T12:00:00Z");
        assert!(Window::new(now, 6, 120, 7).is_ok());
        for lookback in [7, 8, 30] {
            assert_eq!(
                Window::new(now, lookback, 120, 7),
                Err(ReconcileError::LookbackNotBelowIntake {
                    lookback,
                    intake: 7
                })
            );
        }
        assert!(
            Window::new(now, 3, 120, 3).is_err(),
            "the intake window is the setting, not a constant"
        );
        assert!(
            Window::new(now, 3, 3 * 24 * 60, 7).is_err(),
            "a settle time that leaves no window"
        );
        assert!(Window::new(now, 3, 3 * 24 * 60 - 1, 7).is_ok());
    }

    #[test]
    fn the_partition_days_of_a_window_are_listed_in_the_exporters_timezone() {
        let window = Window::new(at("2026-12-05T01:00:00Z"), 3, 120, 7).unwrap();
        assert_eq!(
            partition().day_prefixes(&window, at("2026-12-05T01:00:00Z")),
            [
                "telemetry/usage/year=2026/month=12/day=02/",
                "telemetry/usage/year=2026/month=12/day=03/",
                "telemetry/usage/year=2026/month=12/day=04/",
                "telemetry/usage/year=2026/month=12/day=05/",
            ]
        );
        let east = Partition {
            offset: Partition::parse_offset("+02:00").unwrap(),
            ..partition()
        };
        let prefixes = east.day_prefixes(&window, at("2026-12-05T01:00:00Z"));
        assert_eq!(
            prefixes.first().unwrap(),
            "telemetry/usage/year=2026/month=12/day=02/"
        );
        assert_eq!(
            prefixes.last().unwrap(),
            "telemetry/usage/year=2026/month=12/day=05/"
        );
        let flat = Partition {
            prefix: String::new(),
            format: "%Y/%m/%d/%H/%M".into(),
            ..partition()
        };
        assert_eq!(
            flat.day_prefixes(&window, at("2026-12-05T01:00:00Z"))[0],
            "2026/12/02/"
        );
        let hourly = Partition {
            format: "%H".into(),
            ..partition()
        };
        assert_eq!(
            hourly.day_prefixes(&window, at("2026-12-05T01:00:00Z")),
            ["telemetry/usage/"],
            "a format with no date directory lists the whole prefix"
        );
    }

    #[test]
    fn only_the_logs_objects_of_the_exporter_are_read() {
        let p = Partition {
            file_prefix: "gw-".into(),
            ..partition()
        };
        assert!(p.is_log_object("a/b/gw-logs_123456789.json.gz"));
        assert!(!p.is_log_object("a/b/gw-metrics_123456789.json.gz"));
        assert!(!p.is_log_object("a/b/logs_123456789.json.gz"));
        assert!(partition().is_log_object("a/logs_1.json"));
    }

    #[test]
    fn the_partition_settings_are_checked() {
        assert!(Partition::check_format(DEFAULT_PARTITION_FORMAT).is_ok());
        assert!(Partition::check_format("%Q").is_err());
        assert!(Partition::check_format("/%Y").is_err());
        assert!(Partition::parse_offset("Europe/London").is_err());
        assert!(Partition::parse_offset("+01:30").is_ok());
        assert_eq!(Partition::parse_offset("UTC").unwrap().local_minus_utc(), 0);
    }

    #[test]
    fn a_usage_record_has_its_debits_occurred_at_to_the_nanosecond() {
        let call = event(1000, 400, 0, 64);
        let reads = read_records(otlp(&call, true).to_string().as_bytes()).unwrap();
        let Read::Usage(record) = &reads[0] else {
            panic!("a usage record: {reads:?}")
        };
        assert_eq!(record.occurred_at, call.occurred_at);
        assert!(!record.time_from_log);
    }

    #[test]
    fn an_older_record_falls_back_to_the_log_time() {
        let call = event(1000, 400, 0, 64);
        let reads = read_records(otlp(&call, false).to_string().as_bytes()).unwrap();
        let Read::Usage(record) = &reads[0] else {
            panic!("a usage record: {reads:?}")
        };
        assert!(record.time_from_log);
        assert_eq!(
            record.occurred_at, call.occurred_at,
            "timeUnixNano is 0, so the observed time"
        );
    }

    #[test]
    fn a_log_record_that_is_not_usage_is_never_read_further() {
        let other = json!({"resourceLogs": [{"scopeLogs": [{"logRecords": [
            {"eventName": "something.else", "body": {"stringValue": "a prompt that must never be read"},
             "attributes": [{"key": "event_id", "value": {"stringValue": "x"}}]},
            {"body": {"stringValue": "an application log line"}, "attributes": []}
        ]}]}]});
        let reads = read_records(other.to_string().as_bytes()).unwrap();
        assert_eq!(reads, [Read::Other, Read::Other]);
        assert!(read_records(b"not json").is_err());
        // Two documents one after the other, as a copy of the archive may hold them.
        let two = format!(
            "{}\n{}",
            otlp(&event(1, 0, 0, 1), true),
            otlp(&event(2, 0, 0, 1), true)
        );
        assert_eq!(read_records(two.as_bytes()).unwrap().len(), 2);
    }

    // Parity by construction: the record becomes a batch through `Batch::for_call`, which the live debit uses too.
    #[test]
    fn a_record_builds_the_same_batch_as_the_live_debit_with_the_switch_off_and_on() {
        for (call, meter) in [
            (event(1000, 400, 0, 64), false),
            (event(1000, 400, 150, 64), false),
            (event(1000, 400, 150, 64), true),
            (event(100, 80, 50, 0), true),
            (event(100, 0, 100, 0), true),
            (event(10, 30, 0, 5), true),
        ] {
            let reads = read_records(otlp(&call, true).to_string().as_bytes()).unwrap();
            let Read::Usage(record) = &reads[0] else {
                panic!("a usage record")
            };
            let live = Batch::with_cache_write_meter(&call, call.occurred_at, meter);
            assert_eq!(record.batch(meter), live, "meter switch {meter}");
            if let Some(live) = live {
                assert_eq!(record.batch(meter).unwrap().usage(), live.usage());
            }
        }
        let call = event(1000, 400, 150, 64);
        let reads = read_records(otlp(&call, true).to_string().as_bytes()).unwrap();
        let Read::Usage(record) = &reads[0] else {
            panic!("a usage record")
        };
        let ids: Vec<_> = record
            .batch(true)
            .unwrap()
            .meters
            .into_iter()
            .map(|m| (m.event_id, m.meter, m.quantity))
            .collect();
        assert_eq!(
            ids,
            [
                ("e1:input".to_owned(), METER_INPUT.to_owned(), 450),
                ("e1:cached".to_owned(), "tokens.cached".to_owned(), 400),
                (
                    "e1:cache_write".to_owned(),
                    METER_CACHE_WRITE.to_owned(),
                    150
                ),
                ("e1:output".to_owned(), "tokens.output".to_owned(), 64),
            ]
        );
    }

    #[test]
    fn a_transcription_record_builds_the_same_audio_seconds_batch_as_the_live_debit() {
        let call = UsageEvent {
            billing: crate::catalogue::Billing::Priced,
            operation: "transcription",
            audio_ms: Some(2_300),
            billed_seconds: Some(3),
            ..event(0, 0, 0, 0)
        };
        let reads = read_records(otlp(&call, true).to_string().as_bytes()).unwrap();
        let Read::Usage(record) = &reads[0] else {
            panic!("a usage record")
        };
        assert_eq!(record.billed_seconds, 3);
        for meter in [false, true] {
            let live = Batch::with_cache_write_meter(&call, call.occurred_at, meter).unwrap();
            assert_eq!(record.batch(meter), Some(live.clone()));
            let sent: Vec<_> = live
                .usage()
                .into_iter()
                .map(|e| (e.event_id, e.meter, e.quantity, e.dimensions))
                .collect();
            assert_eq!(
                sent,
                [(
                    "e1:seconds".to_owned(),
                    "audio.seconds".to_owned(),
                    3,
                    vec![("model".to_owned(), "m".to_owned())]
                )]
            );
        }
    }

    #[test]
    fn a_speech_record_builds_the_same_characters_batch_as_the_live_debit() {
        // Non-ASCII on purpose: the quantity is Unicode scalar values, not bytes and not UTF-16 units.
        let input = "Héllo wörld, 你好 🎉";
        let chars = input.chars().count() as u64;
        assert_ne!(chars as usize, input.len());
        let call = UsageEvent {
            billing: crate::catalogue::Billing::Priced,
            operation: "speech",
            input_chars: Some(chars),
            audio_bytes: Some(48_000),
            voice: Some("alloy".into()),
            ..event(0, 0, 0, 0)
        };
        let reads = read_records(otlp(&call, true).to_string().as_bytes()).unwrap();
        let Read::Usage(record) = &reads[0] else {
            panic!("a usage record")
        };
        assert_eq!(record.input_chars, chars);
        for meter in [false, true] {
            let live = Batch::with_cache_write_meter(&call, call.occurred_at, meter).unwrap();
            assert_eq!(record.batch(meter), Some(live.clone()));
            let sent: Vec<_> = live
                .usage()
                .into_iter()
                .map(|e| (e.event_id, e.meter, e.quantity, e.dimensions))
                .collect();
            assert_eq!(
                sent,
                [(
                    "e1:characters".to_owned(),
                    "tts.characters".to_owned(),
                    chars as i64,
                    vec![("model".to_owned(), "m".to_owned())]
                )]
            );
        }
    }

    #[test]
    fn a_session_record_builds_the_same_block_events_as_the_live_session_queued() {
        use crate::debit::{AUDIO_BLOCK_SECONDS, AudioBlock, audio_blocks};
        for billed in [1_u64, 59, 60, 61, 131, 180] {
            let call = UsageEvent {
                billing: crate::catalogue::Billing::Priced,
                operation: "transcription",
                audio_ms: Some(billed * 1000),
                billed_seconds: Some(billed),
                upstream_audio_ms: Some(billed * 1000 + 700),
                segments: Some(2),
                first_partial_ms: Some(900),
                ..event(0, 0, 0, 0)
            };
            let reads = read_records(otlp(&call, true).to_string().as_bytes()).unwrap();
            let Read::Usage(record) = &reads[0] else {
                panic!("a usage record")
            };
            assert!(record.streamed);
            // What the session queued: a block when each minute completes, then the rest.
            let live: Vec<_> = (0..billed / AUDIO_BLOCK_SECONDS)
                .map(|index| AudioBlock {
                    index,
                    seconds: AUDIO_BLOCK_SECONDS,
                })
                .chain((billed % AUDIO_BLOCK_SECONDS > 0).then_some(AudioBlock {
                    index: billed / AUDIO_BLOCK_SECONDS,
                    seconds: billed % AUDIO_BLOCK_SECONDS,
                }))
                .map(|block| block.meter("e1"))
                .collect();
            assert_eq!(audio_blocks(billed).len(), live.len());
            let batch = record.batch(false).expect("a batch");
            assert_eq!(batch.meters, live, "{billed} s");
            assert_eq!(
                batch.meters.iter().map(|m| m.quantity).sum::<i64>(),
                billed as i64
            );
            assert!(batch.meters.iter().all(|m| m.meter == "audio.seconds"));
            // The same record without `upstream_audio_ms` is a file's: one event.
            let file = UsageEvent {
                billing: crate::catalogue::Billing::Priced,
                upstream_audio_ms: None,
                ..call
            };
            let reads = read_records(otlp(&file, true).to_string().as_bytes()).unwrap();
            let Read::Usage(record) = &reads[0] else {
                panic!("a usage record")
            };
            assert_eq!(record.batch(false).unwrap().meters.len(), 1);
        }
    }

    #[test]
    fn a_call_that_used_nothing_builds_no_batch() {
        let reads = read_records(otlp(&event(0, 0, 0, 0), true).to_string().as_bytes()).unwrap();
        let Read::Usage(record) = &reads[0] else {
            panic!("a usage record")
        };
        assert_eq!(record.batch(false), None);
        assert_eq!(record.batch(true), None);
    }

    #[test]
    fn a_time_within_ten_seconds_of_a_utc_midnight_is_ambiguous() {
        assert!(near_midnight(at("2026-12-05T00:00:03Z")));
        assert!(near_midnight(at("2026-12-04T23:59:55Z")));
        assert!(!near_midnight(at("2026-12-05T00:00:10Z")));
        assert!(!near_midnight(at("2026-12-04T23:59:49Z")));
    }
}

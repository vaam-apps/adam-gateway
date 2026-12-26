//! The debit reconciler (ADR-AG-0008) against a fake S3 (an in-process HTTP server that checks the SigV4 header and answers
//! `ListObjectsV2` in pages and `GetObject`) and a fake adam-treasury that answers `replayed`, `accepted` and `refused`
//! on the real `recordRawUsage` wire, through the real `Treasury` adapter.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::sync::Arc;
use std::time::Duration;

use adam_billing::{Settings, Treasury};
use adam_gateway::reconcile::{
    DEFAULT_PARTITION_FORMAT, Options, Partition, ReconcileError, Summary, run,
};
use adam_gateway::s3::{S3Client, S3Settings};
use adam_gateway::telemetry::Pipelines;
use adam_service::config::file::SecretString;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use chrono::{DateTime, SecondsFormat, Utc};
use opentelemetry_sdk::logs::InMemoryLogExporter;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
use opentelemetry_sdk::trace::InMemorySpanExporter;
use serde_json::{Value, json};
use tokio::sync::Mutex;

const NOW: &str = "2026-12-05T12:00:00Z";

fn at(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

// ---- the fake S3 ----

#[derive(Clone, Default)]
struct S3State {
    objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    /// `(method, path, has a SigV4 authorization)` of each request.
    seen: Arc<Mutex<Vec<(String, String, bool)>>>,
    fail_listing: Arc<Mutex<bool>>,
}

fn gz(text: &str) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(text.as_bytes()).unwrap();
    encoder.finish().unwrap()
}

fn query_of(uri: &axum::http::Uri) -> BTreeMap<String, String> {
    uri.query()
        .unwrap_or_default()
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (k.to_owned(), percent_decode(v))
        })
        .collect()
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            out.push(u8::from_str_radix(&text[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

async fn s3_handle(State(state): State<S3State>, request: Request) -> Response {
    let authorized = request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.starts_with("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/")
                && v.contains("/us-east-1/s3/aws4_request")
                && v.contains("SignedHeaders=host;x-amz-content-sha256;x-amz-date")
        })
        && request.headers().contains_key("x-amz-date");
    let path = percent_decode(request.uri().path());
    state
        .seen
        .lock()
        .await
        .push((request.method().to_string(), path.clone(), authorized));
    if !authorized {
        return StatusCode::FORBIDDEN.into_response();
    }
    let bucket_path = "/telemetry";
    if path == bucket_path || path == format!("{bucket_path}/") {
        if *state.fail_listing.lock().await {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        let query = query_of(request.uri());
        assert_eq!(query.get("list-type").map(String::as_str), Some("2"));
        let prefix = query.get("prefix").cloned().unwrap_or_default();
        let objects = state.objects.lock().await;
        let keys: Vec<&String> = objects.keys().filter(|k| k.starts_with(&prefix)).collect();
        // Pages of two keys, to make the reader follow the token.
        let start = query
            .get("continuation-token")
            .map_or(0, |t| t.trim_start_matches("page-").parse().unwrap());
        let page: Vec<&&String> = keys.iter().skip(start).take(2).collect();
        let more = start + 2 < keys.len();
        let mut xml = String::from("<ListBucketResult><Name>telemetry</Name>");
        xml.push_str(&format!("<IsTruncated>{more}</IsTruncated>"));
        for key in page {
            xml.push_str(&format!(
                "<Contents><Key>{key}</Key><Size>1</Size></Contents>"
            ));
        }
        if more {
            xml.push_str(&format!(
                "<NextContinuationToken>page-{}</NextContinuationToken>",
                start + 2
            ));
        }
        xml.push_str("</ListBucketResult>");
        return ([("content-type", "application/xml")], xml).into_response();
    }
    let key = path.trim_start_matches("/telemetry/").to_owned();
    match state.objects.lock().await.get(&key) {
        Some(bytes) => (
            [
                ("content-encoding", "gzip"),
                ("content-type", "application/json"),
            ],
            bytes.clone(),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn serve_s3(state: &S3State) -> String {
    let app = Router::new()
        .fallback(any(s3_handle))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

// ---- the fake adam-treasury ----

type Call = (Option<String>, Option<String>, Option<String>, Vec<Value>);

#[derive(Clone, Default)]
struct TreasuryState {
    /// The event ids it has taken in.
    known: Arc<Mutex<BTreeSet<String>>>,
    /// `(x-account-id, x-edge-sub, idempotency key, the events of the body)` of each call.
    calls: Arc<Mutex<Vec<Call>>>,
    down: Arc<Mutex<bool>>,
}

async fn treasury_handle(State(state): State<TreasuryState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    assert!(
        parts.uri.path().ends_with("/v1/$procs/recordRawUsage"),
        "{}",
        parts.uri
    );
    if *state.down.lock().await {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({"code": "UNAVAILABLE", "message": "down"})),
        )
            .into_response();
    }
    let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let events = body["args"]["events"].as_array().unwrap().clone();
    let header = |name: &str| {
        parts
            .headers
            .get(name)
            .map(|v| v.to_str().unwrap().to_owned())
    };
    state.calls.lock().await.push((
        header("x-account-id"),
        header("x-edge-sub"),
        header("idempotency-key"),
        events.clone(),
    ));
    // An unpriced model refuses the whole batch, as adam-treasury does.
    if events
        .iter()
        .any(|e| e["dimensions"][0]["value"] == "unpriced-model")
    {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            axum::Json(
                json!({"code": "VALIDATION", "message": "unpriced_meter: no price for the meter"}),
            ),
        )
            .into_response();
    }
    let mut known = state.known.lock().await;
    let (mut accepted, mut replayed) = (0, 0);
    let mut answers = Vec::new();
    for event in &events {
        let id = event["eventId"].as_str().unwrap().to_owned();
        let answer = if known.insert(id.clone()) {
            accepted += 1;
            "accepted"
        } else {
            replayed += 1;
            "replayed"
        };
        answers.push(json!({"eventId": id, "answer": answer}));
    }
    axum::Json(json!({"accepted": accepted, "replayed": replayed, "answers": answers}))
        .into_response()
}

async fn serve_treasury(state: &TreasuryState) -> String {
    let app = Router::new()
        .fallback(any(treasury_handle))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

// ---- the archive's content ----

struct Rec {
    id: &'static str,
    account: &'static str,
    model: &'static str,
    prompt: u64,
    cached: u64,
    written: u64,
    completion: u64,
    occurred: &'static str,
    /// Whether the record carries the debit's `occurred_at` (a record written before ADR-AG-0008 does not).
    stamped: bool,
}

impl Rec {
    fn new(id: &'static str, occurred: &'static str) -> Self {
        Self {
            id,
            account: "acc-1",
            model: "m1",
            prompt: 1000,
            cached: 400,
            written: 0,
            completion: 64,
            occurred,
            stamped: true,
        }
    }

    fn json(&self) -> Value {
        let s = |k: &str, v: &str| json!({"key": k, "value": {"stringValue": v}});
        let i = |k: &str, v: u64| json!({"key": k, "value": {"intValue": v.to_string()}});
        let time = at(self.occurred);
        let mut attributes = vec![
            s("account_id", self.account),
            s("model", self.model),
            s("event_id", self.id),
            i("prompt_tokens", self.prompt),
            i("completion_tokens", self.completion),
            i("cached_tokens", self.cached),
            // What the usage record carries besides, and the reconciler must not use.
            s("provider", "p"),
            i("duration_ms", 12),
        ];
        if self.written > 0 {
            attributes.push(i("cache_write_tokens", self.written));
        }
        if self.stamped {
            attributes.push(s(
                "occurred_at",
                &time.to_rfc3339_opts(SecondsFormat::Nanos, true),
            ));
        }
        json!({
            "timeUnixNano": "0",
            "observedTimeUnixNano": time.timestamp_nanos_opt().unwrap().to_string(),
            "eventName": "another.llm_gateway.usage",
            "severityText": "INFO",
            "attributes": attributes,
            // A body must never be read: it would be a prompt in a real log.
            "body": {"stringValue": "PROMPT-TEXT-THAT-MUST-NEVER-APPEAR"},
        })
    }
}

fn object(records: Vec<Value>) -> Vec<u8> {
    gz(&json!({"resourceLogs": [{"scopeLogs": [{"logRecords": records}]}]}).to_string())
}

struct World {
    s3: S3State,
    s3_url: String,
    treasury: TreasuryState,
    treasury_url: String,
    pipelines: Pipelines,
    metrics: InMemoryMetricExporter,
}

async fn world() -> World {
    let s3 = S3State::default();
    let treasury = TreasuryState::default();
    let metrics = InMemoryMetricExporter::default();
    World {
        s3_url: serve_s3(&s3).await,
        treasury_url: serve_treasury(&treasury).await,
        s3,
        treasury,
        pipelines: Pipelines::with_exporters(
            "test",
            InMemorySpanExporter::default(),
            metrics.clone(),
            InMemoryLogExporter::default(),
        ),
        metrics,
    }
}

impl World {
    async fn put(&self, key: &str, bytes: Vec<u8>) {
        self.s3.objects.lock().await.insert(key.to_owned(), bytes);
    }

    fn counter(&self, outcome: &str) -> u64 {
        self.pipelines.flush();
        let mut total = 0;
        for resource in self.metrics.get_finished_metrics().unwrap() {
            for scope in resource.scope_metrics() {
                for metric in scope.metrics() {
                    if metric.name() != "llm_reconcile_total" {
                        continue;
                    }
                    if let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() {
                        for point in sum.data_points() {
                            if point.attributes().any(|kv| {
                                kv.key.as_str() == "outcome" && kv.value.as_str() == outcome
                            }) {
                                total = total.max(point.value());
                            }
                        }
                    }
                }
            }
        }
        total
    }

    async fn reconcile(
        &self,
        lookback: u64,
        cache_write_meter: bool,
    ) -> Result<Summary, ReconcileError> {
        let source = S3Client::new(S3Settings {
            endpoint: self.s3_url.clone(),
            region: "us-east-1".into(),
            bucket: "telemetry".into(),
            path_style: true,
            access_key_id: SecretString::new("AKIDEXAMPLE"),
            secret_access_key: SecretString::new("secret-never-logged"),
            timeout: Duration::from_secs(5),
        })
        .unwrap();
        let billing = Treasury::new(Settings::new(self.treasury_url.clone())).unwrap();
        let partition = Partition {
            prefix: "llm-usage".into(),
            format: DEFAULT_PARTITION_FORMAT.into(),
            offset: Partition::parse_offset("UTC").unwrap(),
            file_prefix: String::new(),
        };
        let options = Options {
            attempts: 2,
            backoff: Duration::from_millis(1),
            ..Options::new(cache_write_meter)
        };
        run(
            at(NOW),
            lookback,
            120,
            7,
            &partition,
            &source,
            &billing,
            &self.pipelines.telemetry(),
            &options,
        )
        .await
    }

    async fn sent_ids(&self) -> BTreeSet<String> {
        self.treasury
            .calls
            .lock()
            .await
            .iter()
            .flat_map(|c| {
                c.3.iter()
                    .map(|e| e["eventId"].as_str().unwrap().to_owned())
            })
            .collect()
    }
}

const DAY4: &str = "llm-usage/year=2026/month=12/day=04/hour=10/logs_100000001.json.gz";
const DAY5: &str = "llm-usage/year=2026/month=12/day=05/hour=09/logs_100000002.json.gz";
const DAY5B: &str = "llm-usage/year=2026/month=12/day=05/hour=11/logs_100000003.json.gz";

/// An archive with one of each kind of record, and a treasury that already has `known`.
async fn archive(w: &World) {
    w.treasury.known.lock().await.insert("e-known:input".into());
    w.treasury
        .known
        .lock()
        .await
        .insert("e-known:cached".into());
    w.treasury
        .known
        .lock()
        .await
        .insert("e-known:output".into());
    let mut zero = Rec::new("e-zero", "2026-12-04T08:00:00Z");
    (zero.prompt, zero.cached, zero.completion) = (0, 0, 0);
    let mut old = Rec::new("e-oldstyle", "2026-12-04T15:20:00.5Z");
    old.stamped = false;
    let mut midnight = Rec::new("e-midnight", "2026-12-04T00:00:04Z");
    midnight.stamped = false;
    let mut unpriced = Rec::new("e-unpriced", "2026-12-04T09:00:00Z");
    unpriced.model = "unpriced-model";
    let mut written = Rec::new("e-written", "2026-12-04T09:30:00Z");
    written.written = 150;
    w.put(
        DAY4,
        object(vec![
            Rec::new("e-known", "2026-12-04T07:00:00.000000123Z").json(),
            Rec::new("e-lost", "2026-12-04T07:30:00.987654321Z").json(),
            zero.json(),
            old.json(),
            midnight.json(),
            // An application log line in the same stream.
            json!({"observedTimeUnixNano": "1", "body": {"stringValue": "PROMPT-TEXT-THAT-MUST-NEVER-APPEAR"}, "attributes": []}),
            // A record of another event name.
            json!({"eventName": "other.event", "attributes": [{"key": "event_id", "value": {"stringValue": "e-other"}}]}),
            // Too old for the window (three days back is 2026-12-02T12:00).
            Rec::new("e-ancient", "2026-12-02T11:59:59Z").json(),
        ]),
    )
    .await;
    w.put(
        DAY5,
        object(vec![
            // The same call twice in the archive (a collector's retry).
            Rec::new("e-lost", "2026-12-04T07:30:00.987654321Z").json(),
            unpriced.json(),
            written.json(),
        ]),
    )
    .await;
    w.put(
        DAY5B,
        object(vec![
            // Younger than the settle time (two hours before NOW is 10:00).
            Rec::new("e-young", "2026-12-05T11:00:00Z").json(),
        ]),
    )
    .await;
    // The same partition, another signal: never read (it is not even gzip).
    w.put(
        "llm-usage/year=2026/month=12/day=05/hour=09/metrics_100000009.json.gz",
        b"not a logs object".to_vec(),
    )
    .await;
}

#[tokio::test]
async fn it_resends_each_call_and_reports_replayed_accepted_and_refused() {
    let w = world().await;
    archive(&w).await;
    let summary = w.reconcile(3, false).await.unwrap();

    // The calls: one request per call, never mixed, with the live debit's identity.
    let calls = w.treasury.calls.lock().await.clone();
    let mut by_call: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (account, subject, key, events) in &calls {
        assert_eq!(account.as_deref(), Some("acc-1"), "x-account-id");
        assert_eq!(subject.as_deref(), Some("acc-1"), "x-edge-sub");
        let first = events[0]["eventId"].as_str().unwrap();
        assert_eq!(
            key.as_deref(),
            Some(format!("adam-gateway:reconcile:2026-12-05:{first}").as_str()),
            "the reconciler's own key, with the run's UTC date (ADR-AG-0008), never the live debit's"
        );
        let call = first.split(':').next().unwrap().to_owned();
        for event in events {
            assert_eq!(
                event["eventId"]
                    .as_str()
                    .unwrap()
                    .split(':')
                    .next()
                    .unwrap(),
                call
            );
        }
        by_call.insert(
            call,
            events
                .iter()
                .map(|e| e["eventId"].as_str().unwrap().to_owned())
                .collect(),
        );
    }
    let sent: BTreeSet<&str> = by_call.keys().map(String::as_str).collect();
    assert_eq!(
        sent,
        BTreeSet::from(["e-known", "e-lost", "e-oldstyle", "e-unpriced", "e-written"]),
        "not sent: the zero-token call, the other log lines, the ancient and the young ones, the midnight fallback, the duplicate"
    );
    assert_eq!(
        by_call["e-lost"],
        ["e-lost:input", "e-lost:cached", "e-lost:output"]
    );
    // The switch is off: cache writes stay in the input, as the live debit has them.
    assert_eq!(
        by_call["e-written"],
        ["e-written:input", "e-written:cached", "e-written:output"]
    );

    // The original time, to the nanosecond, is the `occurredAt` of the events.
    let lost = calls
        .iter()
        .find(|c| c.3[0]["eventId"] == "e-lost:input")
        .unwrap();
    assert_eq!(lost.3[0]["occurredAt"], "2026-12-04T07:30:00.987654321Z");
    assert_eq!(lost.3[0]["quantity"], "600");
    assert_eq!(
        lost.3[0]["dimensions"],
        json!([{"key": "model", "value": "m1"}])
    );

    assert_eq!(summary.replayed, 3, "{summary:?}");
    assert_eq!(
        summary.accepted,
        3 + 3 + 3,
        "e-lost, e-oldstyle and e-written: three events each"
    );
    assert_eq!(summary.refused, 3, "the unpriced call's whole batch");
    assert_eq!(summary.unreached, 0);
    assert_eq!(summary.s3_errors, 0);
    assert_eq!(summary.batches, 5);
    assert_eq!(
        (
            summary.unmetered,
            summary.ambiguous,
            summary.duplicates,
            summary.outside_window,
            summary.not_usage
        ),
        (1, 1, 1, 2, 2)
    );
    assert_eq!(summary.objects, 3, "the metrics object is not read");
    assert!(summary.failed());
    assert_eq!(summary.exit_code(), 1, "a refused batch is a failure");

    // The counters.
    assert_eq!(w.counter("replayed"), 3);
    assert_eq!(w.counter("accepted"), 9);
    assert_eq!(w.counter("refused"), 3);

    // It only reads: every request to the store was a signed GET.
    let seen = w.s3.seen.lock().await;
    assert!(
        seen.iter()
            .all(|(method, _, signed)| method == "GET" && *signed),
        "{seen:?}"
    );
}

#[tokio::test]
async fn a_second_run_finds_everything_replayed_and_the_run_is_clean() {
    let w = world().await;
    let mut ok = Rec::new("e-ok", "2026-12-04T07:30:00Z");
    ok.completion = 10;
    w.put(DAY4, object(vec![ok.json()])).await;
    let first = w.reconcile(3, false).await.unwrap();
    assert_eq!((first.accepted, first.replayed), (3, 0));
    assert_eq!(
        first.exit_code(),
        0,
        "an accepted event is logged, not a failure"
    );
    let second = w.reconcile(3, false).await.unwrap();
    assert_eq!((second.accepted, second.replayed), (0, 3));
    assert_eq!(second.exit_code(), 0);
}

/// The archive holds the 36-character UUID v4 ids of calls before 2026-12-07 and the 26-character ULID ids after it: both are
/// rebuilt and resent, each with its own meter suffixes.
#[tokio::test]
async fn a_uuid_v4_id_and_a_ulid_id_in_the_archive_are_both_resent() {
    const V4: &str = "9b2f1c64-7d3e-4a58-8f0b-3c6d5e1a7b92";
    const ULID: &str = "01FWHE4YDGFK1SHH6W1G60EECF";
    let w = world().await;
    w.put(
        DAY4,
        object(vec![
            Rec::new(V4, "2026-12-04T07:30:00Z").json(),
            Rec::new(ULID, "2026-12-04T08:30:00Z").json(),
        ]),
    )
    .await;
    let summary = w.reconcile(3, false).await.unwrap();
    assert_eq!(summary.batches, 2, "{summary:?}");
    assert_eq!(summary.accepted, 6, "{summary:?}");
    assert_eq!(summary.refused, 0, "{summary:?}");
    let calls = w.treasury.calls.lock().await.clone();
    let mut ids: Vec<String> = calls
        .iter()
        .flat_map(|c| {
            c.3.iter()
                .map(|e| e["eventId"].as_str().unwrap().to_owned())
        })
        .collect();
    ids.sort();
    let mut want: Vec<String> = [ULID, V4]
        .iter()
        .flat_map(|id| ["cached", "input", "output"].map(|m| format!("{id}:{m}")))
        .collect();
    want.sort();
    assert_eq!(ids, want);
}

#[tokio::test]
async fn the_cache_write_switch_is_honoured_as_the_live_debit_does() {
    let w = world().await;
    let mut written = Rec::new("e-written", "2026-12-04T09:30:00Z");
    written.written = 150;
    w.put(DAY4, object(vec![written.json()])).await;
    w.reconcile(3, true).await.unwrap();
    let calls = w.treasury.calls.lock().await.clone();
    let events: Vec<(String, String, String)> = calls[0]
        .3
        .iter()
        .map(|e| {
            (
                e["eventId"].as_str().unwrap().to_owned(),
                e["meter"].as_str().unwrap().to_owned(),
                e["quantity"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        events,
        [
            (
                "e-written:input".to_owned(),
                "tokens.input".to_owned(),
                "450".to_owned()
            ),
            (
                "e-written:cached".to_owned(),
                "tokens.cached".to_owned(),
                "400".to_owned()
            ),
            (
                "e-written:cache_write".to_owned(),
                "tokens.cache_write".to_owned(),
                "150".to_owned()
            ),
            (
                "e-written:output".to_owned(),
                "tokens.output".to_owned(),
                "64".to_owned()
            ),
        ]
    );
}

#[tokio::test]
async fn a_failed_read_of_the_archive_is_counted_and_fails_the_run() {
    let w = world().await;
    archive(&w).await;
    *w.s3.fail_listing.lock().await = true;
    let summary = w.reconcile(3, false).await.unwrap();
    assert_eq!(
        summary.s3_errors, 4,
        "one listing per partition day (02, 03, 04, 05)"
    );
    assert_eq!(summary.batches, 0);
    assert_eq!(summary.exit_code(), 1);
    assert!(w.treasury.calls.lock().await.is_empty());

    let w = world().await;
    w.put(DAY4, b"{ this is not json".to_vec()).await;
    let summary = w.reconcile(3, false).await.unwrap();
    assert_eq!(summary.s3_errors, 1, "an object that is not OTLP JSON");
    assert_eq!(summary.exit_code(), 1);
}

#[tokio::test]
async fn an_unreachable_treasury_is_not_reconciled_and_fails_the_run() {
    let w = world().await;
    archive(&w).await;
    *w.treasury.down.lock().await = true;
    let summary = w.reconcile(3, false).await.unwrap();
    assert_eq!(summary.unreached, 3 * 5);
    assert_eq!(
        (summary.accepted, summary.replayed, summary.refused),
        (0, 0, 0)
    );
    assert_eq!(summary.exit_code(), 1);
}

#[tokio::test]
async fn a_lookback_at_or_above_the_intake_window_reads_and_sends_nothing() {
    let w = world().await;
    archive(&w).await;
    for lookback in [7, 10] {
        assert_eq!(
            w.reconcile(lookback, false).await.unwrap_err(),
            ReconcileError::LookbackNotBelowIntake {
                lookback,
                intake: 7
            }
        );
    }
    assert!(w.s3.seen.lock().await.is_empty());
    assert!(w.treasury.calls.lock().await.is_empty());
    assert!(w.sent_ids().await.is_empty());
}

// ---- parity with the live debit, through the real usage sink ----

/// A usage event goes through the live path (the debiting sink over the OTLP log sink); the record it leaves is read back
/// as the collector would archive it, and rebuilt into a batch. The two batches must be the same events: ids, meters,
/// quantities, dimensions, owner, member and `occurredAt`.
#[tokio::test]
async fn the_batch_rebuilt_from_a_live_record_is_the_one_the_live_debit_sent() {
    use adam_billing::FakeBilling;
    use adam_gateway::debit::{DebitQueue, DebitSettings, DebitingSink};
    use adam_gateway::reconcile::{Read, read_records};
    use adam_gateway::usage::{OtelLogSink, UsageEvent, UsageSink};
    use opentelemetry::logs::AnyValue;

    let project = adam_gateway::usage::ProjectUse {
        project_id: "00000000-0000-4000-8000-000000000001".into(),
        member_id: "acc-member".into(),
        currency: "EXA".into(),
    };
    for (cache_write_meter, project) in [
        (false, None),
        (true, None),
        (false, Some(project.clone())),
        (true, Some(project)),
    ] {
        let logs = InMemoryLogExporter::default();
        let pipelines = Pipelines::with_exporters(
            "test",
            InMemorySpanExporter::default(),
            InMemoryMetricExporter::default(),
            logs.clone(),
        );
        let billing = Arc::new(FakeBilling::new());
        let queue = DebitQueue::spawn(
            billing.clone(),
            DebitSettings {
                cache_write_meter,
                ..DebitSettings::default()
            },
            pipelines.telemetry(),
        );
        let sink = DebitingSink::new(
            Arc::new(OtelLogSink::new(&pipelines.telemetry())),
            queue.clone(),
        );
        let occurred_at = at("2026-12-04T07:30:00.987654321Z");
        sink.record(UsageEvent {
            billing: adam_gateway::catalogue::Billing::Priced,
            account_id: "acc-1".into(),
            model: "m1".into(),
            azp: None,
            thread_id: None,
            message_id: None,
            project: project.clone(),
            event_id: "live-1".into(),
            occurred_at,
            operation: "responses",
            provider: "p".into(),
            duration_ms: 5,
            first_token_ms: None,
            prompt_tokens: 1000,
            completion_tokens: 64,
            total_tokens: 1064,
            cached_tokens: 400,
            cache_write_tokens: 150,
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
        })
        .await
        .unwrap();
        queue.flush().await;
        pipelines.flush();
        // The fake keeps events by id, so its order is the ids'; the batch's own order is the meters'.
        let mut sent = billing.recorded().await;
        sent.sort_by(|a, b| a.event_id.cmp(&b.event_id));
        assert!(!sent.is_empty());
        // The owner is charged, for the member who spent.
        let member = if project.is_some() {
            "acc-member"
        } else {
            "acc-1"
        };
        assert!(sent.iter().all(|e| e.owner == "acc-1"
            && e.member == member
            && e.budget.is_some() == project.is_some()));

        // The record the collector would archive: the attributes of the emitted log record, as OTLP JSON.
        let emitted = logs.get_emitted_logs().unwrap();
        let attributes: Vec<Value> = emitted[0]
            .record
            .attributes_iter()
            .map(|(key, value)| {
                let value = match value {
                    AnyValue::String(s) => json!({"stringValue": s.as_str()}),
                    AnyValue::Int(i) => json!({"intValue": i.to_string()}),
                    other => {
                        panic!("an attribute of a kind the collector writes otherwise: {other:?}")
                    }
                };
                json!({"key": key.as_str(), "value": value})
            })
            .collect();
        let document = json!({"resourceLogs": [{"scopeLogs": [{"logRecords": [{
            "timeUnixNano": "0",
            "observedTimeUnixNano": "1796000000000000000",
            "eventName": "another.llm_gateway.usage",
            "attributes": attributes,
        }]}]}]});
        let reads = read_records(document.to_string().as_bytes()).unwrap();
        let Read::Usage(record) = &reads[0] else {
            panic!("a usage record: {reads:?}")
        };
        assert!(
            !record.time_from_log,
            "the record carries the debit's own time"
        );
        let mut rebuilt = record.batch(cache_write_meter).unwrap().usage();
        rebuilt.sort_by(|a, b| a.event_id.cmp(&b.event_id));
        assert_eq!(rebuilt, sent, "cache write meter {cache_write_meter}");
        assert!(rebuilt.iter().all(|e| e.occurred_at == occurred_at));
        assert_eq!(
            rebuilt.iter().any(|e| e.meter == "tokens.cache_write"),
            cache_write_meter
        );
        // A record that lost a part of its project is not sent: it would charge the owner past the project's limits.
        if project.is_some() {
            let mut cut = document.clone();
            cut["resourceLogs"][0]["scopeLogs"][0]["logRecords"][0]["attributes"]
                .as_array_mut()
                .unwrap()
                .retain(|a| a["key"] != "currency");
            let reads = read_records(cut.to_string().as_bytes()).unwrap();
            assert!(!matches!(reads.first(), Some(Read::Usage(_))), "{reads:?}");
        }
    }
}

// ---- the subcommand, as the CronJob runs it ----

const EXAMPLE: &str = include_str!("../config.example.yaml");

/// A collector that takes the job's own telemetry and answers 200.
async fn serve_otlp() -> String {
    let app = Router::new().fallback(any(|| async { axum::Json(json!({})) }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

struct Cli {
    code: i32,
    output: String,
}

/// `adam-gateway --config FILE reconcile` against the fakes. No provider key file exists: the job must not need one.
async fn cli(w: &World, lookback: u64, args: &[&str]) -> Cli {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("otel")).unwrap();
    std::fs::write(dir.path().join("otel/authorization"), "Bearer t\n").unwrap();
    let text = EXAMPLE
        .replace("/secrets/", &format!("{}/", dir.path().display()))
        .replace(
            "url: http://adam-treasury.billing.svc.cluster.local:8080",
            &format!("url: {}", w.treasury_url),
        )
        .replace(
            "endpoint: https://s3.example.com",
            &format!("endpoint: {}", w.s3_url),
        )
        .replace(
            "http://otel-collector.observability.svc.cluster.local:4318",
            &serve_otlp().await,
        )
        .replace("lookbackDays: 3 ", &format!("lookbackDays: {lookback} "));
    let file = dir.path().join("config.yaml");
    std::fs::write(&file, text).unwrap();
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    // The fakes live on this runtime, so the child is waited for on a blocking thread, not on it.
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_adam-gateway"))
            .arg("--config")
            .arg(&file)
            .args(&args)
            .env("RECONCILE_S3_ACCESS_KEY_ID", "AKIDEXAMPLE")
            .env("RECONCILE_S3_SECRET_ACCESS_KEY", "secret-never-logged")
            .env_remove("PORT")
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    Cli {
        code: output.status.code().unwrap(),
        output: format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
    }
}

fn day_key(time: DateTime<Utc>) -> String {
    format!(
        "llm-usage/{}/logs_100000042.json.gz",
        time.format("year=%Y/month=%m/day=%d/hour=%H")
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_subcommand_exits_zero_when_clean_and_one_on_a_refusal_and_names_the_accepted_event() {
    let w = world().await;
    let when = Utc::now() - chrono::TimeDelta::hours(26);
    let stamp = |id: &'static str| {
        let mut rec = Rec::new(id, "2026-01-01T00:00:00Z");
        rec.stamped = false;
        let mut value = rec.json();
        let time = when.to_rfc3339_opts(SecondsFormat::Nanos, true);
        value["observedTimeUnixNano"] = json!(when.timestamp_nanos_opt().unwrap().to_string());
        value["attributes"]
            .as_array_mut()
            .unwrap()
            .push(json!({"key": "occurred_at", "value": {"stringValue": time}}));
        value
    };
    w.treasury.known.lock().await.extend([
        "cli-known:input".into(),
        "cli-known:cached".into(),
        "cli-known:output".into(),
    ]);
    w.put(
        &day_key(when),
        object(vec![stamp("cli-known"), stamp("cli-lost")]),
    )
    .await;

    let clean = cli(&w, 3, &["reconcile"]).await;
    assert_eq!(clean.code, 0, "{}", clean.output);
    assert!(
        clean.output.contains("cli-lost"),
        "the accepted event's id is logged: {}",
        clean.output
    );
    assert!(
        clean.output.contains("reconcile finished"),
        "{}",
        clean.output
    );
    for never in ["PROMPT-TEXT-THAT-MUST-NEVER-APPEAR", "secret-never-logged"] {
        assert!(!clean.output.contains(never), "{never} is in the output");
    }

    // A refused batch makes it exit 1.
    let mut bad = Rec::new("cli-bad", "2026-01-01T00:00:00Z");
    bad.model = "unpriced-model";
    bad.stamped = false;
    let mut value = bad.json();
    value["observedTimeUnixNano"] = json!(when.timestamp_nanos_opt().unwrap().to_string());
    w.put(
        &format!(
            "llm-usage/{}/logs_100000043.json.gz",
            when.format("year=%Y/month=%m/day=%d/hour=%H")
        ),
        object(vec![value]),
    )
    .await;
    let refused = cli(&w, 3, &["reconcile"]).await;
    assert_eq!(refused.code, 1, "{}", refused.output);

    // `--check` proves the settings and sends nothing; a look-back at the intake window is refused at load (78).
    let calls = w.treasury.calls.lock().await.len();
    assert_eq!(cli(&w, 3, &["--check", "reconcile"]).await.code, 0);
    assert_eq!(w.treasury.calls.lock().await.len(), calls);
    let too_far = cli(&w, 7, &["reconcile"]).await;
    assert_eq!(too_far.code, 78, "{}", too_far.output);
    assert!(
        too_far.output.contains("reconcile.lookbackDays"),
        "{}",
        too_far.output
    );
    assert_eq!(
        w.treasury.calls.lock().await.len(),
        calls,
        "nothing was sent"
    );
    assert_eq!(cli(&w, 3, &["reconcile", "extra"]).await.code, 2);
}

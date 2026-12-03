//! A receiver for what the gateway exports over OTLP/HTTP (protobuf). It keeps the three instruments the test
//! needs from every metrics export, as a time series of cumulative readings, and counts the usage records.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, Uri};
use axum::routing::post;
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::metrics::v1::{metric::Data, number_data_point::Value};
use prost::Message;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Notify};

use crate::report::Histogram;

/// One export, as cumulative readings since the gateway started.
#[derive(Clone, Debug)]
pub struct Snapshot {
    /// When it arrived.
    pub at: Instant,
    /// `llm_flush_delay_seconds`.
    pub delay: Histogram,
    /// `llm_flush_late_total`.
    pub late_total: u64,
    /// `llm_streams_active`.
    pub streams_active: i64,
}

/// The receiver's state.
#[derive(Default)]
pub struct Receiver {
    snapshots: Mutex<Vec<Snapshot>>,
    arrived: Notify,
    usage_records: AtomicU64,
}

/// The three instruments of one export request; `None` when it holds none of them.
#[must_use]
pub fn read_metrics(request: &ExportMetricsServiceRequest, at: Instant) -> Option<Snapshot> {
    let mut snap = Snapshot {
        at,
        delay: Histogram::default(),
        late_total: 0,
        streams_active: 0,
    };
    let mut found = false;
    for metric in request
        .resource_metrics
        .iter()
        .flat_map(|r| &r.scope_metrics)
        .flat_map(|s| &s.metrics)
    {
        match (metric.name.as_str(), &metric.data) {
            ("llm_flush_delay_seconds", Some(Data::Histogram(h))) => {
                found = true;
                for point in &h.data_points {
                    if snap.delay.bounds.is_empty() {
                        snap.delay.bounds.clone_from(&point.explicit_bounds);
                        snap.delay.counts = vec![0; point.bucket_counts.len()];
                    }
                    for (i, c) in point.bucket_counts.iter().enumerate() {
                        if let Some(slot) = snap.delay.counts.get_mut(i) {
                            *slot += c;
                        }
                    }
                }
            }
            ("llm_flush_late_total", Some(Data::Sum(s))) => {
                found = true;
                snap.late_total = s
                    .data_points
                    .iter()
                    .map(|p| as_int(p.value.as_ref()))
                    .sum::<i64>()
                    .max(0) as u64;
            }
            ("llm_streams_active", Some(Data::Sum(s))) => {
                found = true;
                snap.streams_active = s.data_points.iter().map(|p| as_int(p.value.as_ref())).sum();
            }
            _ => {}
        }
    }
    found.then_some(snap)
}

fn as_int(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::AsInt(v)) => *v,
        Some(Value::AsDouble(v)) => *v as i64,
        None => 0,
    }
}

impl Receiver {
    /// A new receiver.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Usage log records received so far (`another.llm_gateway.usage`, the only log the gateway sends).
    #[must_use]
    pub fn usage_records(&self) -> u64 {
        self.usage_records.load(Ordering::Relaxed)
    }

    /// The newest export.
    pub async fn latest(&self) -> Option<Snapshot> {
        self.snapshots.lock().await.last().cloned()
    }

    /// The newest export that arrived at or before `t`.
    pub async fn at_or_before(&self, t: Instant) -> Option<Snapshot> {
        self.snapshots
            .lock()
            .await
            .iter()
            .rev()
            .find(|s| s.at <= t)
            .cloned()
    }

    /// The first export after `t`, waiting up to `timeout` for it.
    pub async fn first_after(&self, t: Instant, timeout: Duration) -> Option<Snapshot> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.arrived.notified();
            if let Some(s) = self.snapshots.lock().await.iter().find(|s| s.at > t) {
                return Some(s.clone());
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return None;
            }
        }
    }

    /// Serve OTLP/HTTP on `listener`.
    ///
    /// # Errors
    /// The listener failed.
    pub async fn serve(self: Arc<Self>, listener: TcpListener) -> std::io::Result<()> {
        let app = Router::new().fallback(post(export)).with_state(self);
        axum::serve(listener, app).await
    }
}

async fn export(State(rx): State<Arc<Receiver>>, uri: Uri, body: Bytes) -> StatusCode {
    let at = Instant::now();
    match uri.path() {
        "/v1/metrics" => {
            if let Some(snap) = ExportMetricsServiceRequest::decode(body)
                .ok()
                .and_then(|r| read_metrics(&r, at))
            {
                rx.snapshots.lock().await.push(snap);
                rx.arrived.notify_waiters();
            }
        }
        "/v1/logs" => {
            if let Ok(request) = ExportLogsServiceRequest::decode(body) {
                let n: usize = request
                    .resource_logs
                    .iter()
                    .flat_map(|r| &r.scope_logs)
                    .map(|s| s.log_records.len())
                    .sum();
                rx.usage_records.fetch_add(n as u64, Ordering::Relaxed);
            }
        }
        _ => {}
    }
    StatusCode::OK
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry_proto::tonic::metrics::v1::{
        Histogram as PbHistogram, HistogramDataPoint, Metric, NumberDataPoint, ResourceMetrics,
        ScopeMetrics, Sum,
    };

    #[test]
    fn the_three_instruments_are_read_from_an_export() {
        let metric = |name: &str, data| Metric {
            name: name.into(),
            data: Some(data),
            ..Default::default()
        };
        let point = |v| NumberDataPoint {
            value: Some(Value::AsInt(v)),
            ..Default::default()
        };
        let request = ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                scope_metrics: vec![ScopeMetrics {
                    metrics: vec![
                        metric(
                            "llm_flush_delay_seconds",
                            Data::Histogram(PbHistogram {
                                data_points: vec![HistogramDataPoint {
                                    explicit_bounds: vec![0.0, 0.01],
                                    bucket_counts: vec![5, 3, 1],
                                    ..Default::default()
                                }],
                                aggregation_temporality: 2,
                            }),
                        ),
                        metric(
                            "llm_flush_late_total",
                            Data::Sum(Sum {
                                data_points: vec![point(2)],
                                ..Default::default()
                            }),
                        ),
                        metric(
                            "llm_streams_active",
                            Data::Sum(Sum {
                                data_points: vec![point(7)],
                                ..Default::default()
                            }),
                        ),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        let snap = read_metrics(&request, Instant::now()).expect("a snapshot");
        assert_eq!(snap.delay.counts, [5, 3, 1]);
        assert_eq!((snap.late_total, snap.streams_active), (2, 7));
        assert!(read_metrics(&ExportMetricsServiceRequest::default(), Instant::now()).is_none());
    }
}

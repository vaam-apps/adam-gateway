//! The rate limit of each model (`limits`, decisions of 2026-12-03): per person and in total, a default for a model that
//! names none, 429 with `Retry-After` in each surface's own error shape, and 503 when the counters cannot be read. A limited
//! call reaches neither openbilling nor the provider. The counters are the edge's `RateStore` port; here its in-memory
//! testkit stands in for Redis, with a fixed clock so a window and its `Retry-After` are exact.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use adam_gateway::budget::BudgetMode;
use adam_gateway::config::ModelLimitSection;
use adam_gateway::telemetry::Pipelines;
use adam_gateway::testkit::{AllowedScript, FakeOpenBilling};
use adam_request_verify::testkit::{FixedClock, MemoryStore};
use common::{Harness, LimitsSetup, Options, start};
use opentelemetry_sdk::logs::InMemoryLogExporter;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
use opentelemetry_sdk::trace::InMemorySpanExporter;
use serde_json::{Value, json};

/// 30 seconds into a 60-second window (it began at 1_900_000_020): `Retry-After` is 30.
const NOW: i64 = 1_900_000_050;
const OPENAI: &str = "/openai/v1/responses";
const ANTHROPIC: &str = "/anthropic/v1/messages";

fn limit(per_account: Option<u64>, total: Option<u64>) -> ModelLimitSection {
    ModelLimitSection { per_account, total }
}

async fn gateway(
    default: Option<ModelLimitSection>,
    models: &[(&str, ModelLimitSection)],
) -> (Harness, Arc<MemoryStore>) {
    gateway_with(default, models, Options::default()).await
}

async fn gateway_with(
    default: Option<ModelLimitSection>,
    models: &[(&str, ModelLimitSection)],
    options: Options,
) -> (Harness, Arc<MemoryStore>) {
    let store = MemoryStore::new();
    let harness = start(Options {
        limits: Some(LimitsSetup {
            window_secs: 60,
            default,
            models: models
                .iter()
                .map(|(id, l)| ((*id).to_owned(), *l))
                .collect::<BTreeMap<_, _>>(),
            store: store.clone(),
            clock: FixedClock::at(NOW),
        }),
        ..options
    })
    .await;
    (harness, store)
}

/// A call as `account`: the harness's `post` stamps its own account, so the headers are set here.
fn post_as(harness: &Harness, path: &str, account: &str, body: &Value) -> reqwest::RequestBuilder {
    harness
        .client
        .post(format!("{}{path}", harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", account)
        .header("x-edge-kind", "phone")
        .json(body)
}

async fn responses(harness: &Harness, account: &str, model: &str) -> reqwest::Response {
    post_as(
        harness,
        OPENAI,
        account,
        &json!({"model": model, "input": "hi"}),
    )
    .send()
    .await
    .unwrap()
}

async fn status(harness: &Harness, account: &str, model: &str) -> u16 {
    responses(harness, account, model).await.status().as_u16()
}

#[tokio::test]
async fn a_model_limits_each_person_and_another_person_is_unaffected() {
    let (harness, _) = gateway(None, &[("m-json", limit(Some(2), None))]).await;
    assert_eq!(status(&harness, "acc_a", "m-json").await, 200);
    assert_eq!(status(&harness, "acc_a", "m-json").await, 200);
    assert_eq!(status(&harness, "acc_a", "m-json").await, 429);
    assert_eq!(
        status(&harness, "acc_b", "m-json").await,
        200,
        "another person"
    );
    // The limit is the model's: the same person on another model is not counted.
    assert_eq!(status(&harness, "acc_a", "m-stream").await, 200);
}

#[tokio::test]
async fn a_model_limits_all_callers_together() {
    let (harness, _) = gateway(None, &[("m-json", limit(None, Some(3)))]).await;
    assert_eq!(status(&harness, "acc_a", "m-json").await, 200);
    assert_eq!(status(&harness, "acc_b", "m-json").await, 200);
    assert_eq!(status(&harness, "acc_c", "m-json").await, 200);
    assert_eq!(
        status(&harness, "acc_d", "m-json").await,
        429,
        "the fourth person"
    );
    assert_eq!(status(&harness, "acc_a", "m-json").await, 429);
    assert_eq!(
        status(&harness, "acc_a", "m-stream").await,
        200,
        "the total is the model's"
    );
}

#[tokio::test]
async fn the_person_is_checked_first_so_a_refused_call_does_not_use_the_total() {
    let (harness, _) = gateway(None, &[("m-json", limit(Some(1), Some(2)))]).await;
    assert_eq!(status(&harness, "acc_a", "m-json").await, 200);
    for _ in 0..3 {
        assert_eq!(status(&harness, "acc_a", "m-json").await, 429);
    }
    // One of the total's two is left, though acc_a asked four times.
    assert_eq!(status(&harness, "acc_b", "m-json").await, 200);
    assert_eq!(status(&harness, "acc_c", "m-json").await, 429);
}

#[tokio::test]
async fn the_default_applies_to_a_model_with_no_entry_and_an_entry_replaces_it() {
    let (harness, _) = gateway(
        Some(limit(Some(1), None)),
        &[("m-stream", limit(Some(3), None))],
    )
    .await;
    assert_eq!(status(&harness, "acc_a", "m-json").await, 200);
    assert_eq!(
        status(&harness, "acc_a", "m-json").await,
        429,
        "the default"
    );
    for _ in 0..3 {
        assert_eq!(status(&harness, "acc_a", "m-stream").await, 200);
    }
    assert_eq!(
        status(&harness, "acc_a", "m-stream").await,
        429,
        "its own entry"
    );
}

#[tokio::test]
async fn a_model_listed_with_neither_is_unlimited_even_under_a_default() {
    let (harness, store) =
        gateway(Some(limit(Some(1), None)), &[("m-json", limit(None, None))]).await;
    store.set_down(true); // an unlimited model asks no counter
    for _ in 0..5 {
        assert_eq!(status(&harness, "acc_a", "m-json").await, 200);
    }
}

#[tokio::test]
async fn an_unlisted_model_with_no_default_is_unlimited() {
    let (harness, _) = gateway(None, &[("m-json", limit(Some(1), None))]).await;
    for _ in 0..5 {
        assert_eq!(status(&harness, "acc_a", "m-stream").await, 200);
    }
}

#[tokio::test]
async fn without_the_section_nothing_is_limited() {
    let harness = start(Options::default()).await;
    for _ in 0..5 {
        assert_eq!(status(&harness, "acc_a", "m-json").await, 200);
    }
}

#[tokio::test]
async fn the_openai_surface_answers_429_with_retry_after_and_openais_error() {
    let (harness, _) = gateway(None, &[("m-json", limit(Some(1), None))]).await;
    assert_eq!(status(&harness, "acc_a", "m-json").await, 200);
    let response = responses(&harness, "acc_a", "m-json").await;
    assert_eq!(response.status(), 429);
    assert_eq!(response.headers()["retry-after"], "30");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["type"], "rate_limit_error");
    assert_eq!(body["error"]["code"], "rate_limit_exceeded");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("m-json")
    );
    assert!(
        !body.to_string().contains("acc_a"),
        "no account in an error: {body}"
    );
}

#[tokio::test]
async fn the_total_names_everybody_and_the_anthropic_surface_answers_in_its_own_shape() {
    let (harness, _) = gateway(None, &[("m-json", limit(None, Some(1)))]).await;
    let ask = |account: &'static str| {
        post_as(
            &harness,
            ANTHROPIC,
            account,
            &json!({"model": "m-json", "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}),
        )
        .send()
    };
    assert_eq!(ask("acc_a").await.unwrap().status(), 200);
    let response = ask("acc_b").await.unwrap();
    assert_eq!(response.status(), 429);
    assert_eq!(response.headers()["retry-after"], "30");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "rate_limit_error");
    assert_eq!(
        body["error"]["details"]["error_code"],
        "rate_limit_exceeded"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("all callers")
    );
    assert!(body.get("code").is_none(), "not OpenAI's shape: {body}");
}

#[tokio::test]
async fn a_limited_call_reaches_neither_openbilling_nor_the_provider() {
    let billing = FakeOpenBilling::start(AllowedScript::Allowed).await;
    let billing_source = {
        use adam_billing::{OpenBilling, Settings};
        let timeout = std::time::Duration::from_millis(300);
        let client = OpenBilling::new(Settings::new(&billing.url).timeout(timeout)).unwrap();
        Arc::new(adam_gateway::budget_openbilling::OpenBillingBudget::new(
            Arc::new(client),
            timeout,
        )) as Arc<dyn adam_gateway::budget::BudgetSource>
    };
    let (harness, _) = gateway_with(
        None,
        &[("m-json", limit(Some(1), None))],
        Options {
            budget: Some((BudgetMode::Enforce, billing_source)),
            ..Options::default()
        },
    )
    .await;
    assert_eq!(status(&harness, "acc_a", "m-json").await, 200);
    assert_eq!(harness.stub.seen.lock().await.len(), 1);
    assert_eq!(billing.seen().await.len(), 1);
    assert_eq!(status(&harness, "acc_a", "m-json").await, 429);
    assert_eq!(
        harness.stub.seen.lock().await.len(),
        1,
        "no second provider call"
    );
    assert_eq!(billing.seen().await.len(), 1, "no second balance check");
}

#[tokio::test]
async fn counters_that_cannot_be_read_refuse_the_call_503_and_it_never_reaches_the_provider() {
    let (harness, store) = gateway(None, &[("m-json", limit(Some(5), None))]).await;
    assert_eq!(status(&harness, "acc_a", "m-json").await, 200);
    store.set_down(true);
    let response = responses(&harness, "acc_a", "m-json").await;
    assert_eq!(response.status(), 503);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "rate_limit_unavailable");
    assert_eq!(harness.stub.seen.lock().await.len(), 1);
    // A model with no limit asks no counter, so it is served.
    assert_eq!(status(&harness, "acc_a", "m-stream").await, 200);
    store.set_down(false);
    assert_eq!(
        status(&harness, "acc_a", "m-json").await,
        200,
        "it recovers"
    );
}

#[tokio::test]
async fn the_public_model_list_is_never_limited() {
    let (harness, store) = gateway(Some(limit(Some(1), Some(1))), &[]).await;
    store.set_down(true);
    for path in ["/openai/v1/models", "/anthropic/v1/models"] {
        for _ in 0..3 {
            let response = harness
                .client
                .get(format!("{}{path}", harness.base))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200, "{path}");
        }
    }
}

#[tokio::test]
async fn a_refusal_is_counted_by_model_and_scope_and_never_by_account() {
    let exporter = InMemoryMetricExporter::default();
    let pipelines = Pipelines::with_exporters(
        "test",
        InMemorySpanExporter::default(),
        exporter.clone(),
        InMemoryLogExporter::default(),
    );
    let (harness, _) = gateway_with(
        None,
        &[("m-json", limit(Some(1), None))],
        Options {
            pipelines: Some(pipelines),
            ..Options::default()
        },
    )
    .await;
    assert_eq!(status(&harness, "acc_secret_a", "m-json").await, 200);
    assert_eq!(status(&harness, "acc_secret_a", "m-json").await, 429);
    harness.pipelines.flush();
    let mut points = Vec::new();
    for resource in exporter.get_finished_metrics().unwrap() {
        for scope in resource.scope_metrics() {
            for metric in scope.metrics() {
                if metric.name() != "llm_rate_limited_total" {
                    continue;
                }
                if let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() {
                    for point in sum.data_points() {
                        let attrs: Vec<(String, String)> = point
                            .attributes()
                            .map(|kv| (kv.key.to_string(), kv.value.to_string()))
                            .collect();
                        points.push((point.value(), attrs));
                    }
                }
            }
        }
    }
    assert_eq!(points.len(), 1, "{points:?}");
    let (value, attrs) = &points[0];
    assert_eq!(*value, 1);
    assert_eq!(
        attrs,
        &[
            ("model".to_owned(), "m-json".to_owned()),
            ("scope".to_owned(), "account".to_owned())
        ]
    );
    assert!(
        !format!("{points:?}").contains("acc_secret_a"),
        "no account in a label"
    );
}

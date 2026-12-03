//! The balance check against a stand-in of openbilling (ADR-0058, slice 3): the gateway, over real sockets, asks
//! `getAllowed` through the repository's openbilling adapter (`adam-billing`), in openbilling's headers mode (the
//! caller's edge identity as headers, no token, no currency), and answers 200, 402 or 503 by what it hears. Fail closed (ADR-0004): no answer, a slow answer, an error or an answer that does not read as a verdict is a
//! 503, and a refused call never reaches the provider.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use adam_billing::{OpenBilling, Settings};
use adam_gateway::budget::{BudgetMode, BudgetSource};
use adam_gateway::budget_openbilling::OpenBillingBudget;
use adam_gateway::testkit::{AllowedScript, FakeOpenBilling};
use common::{Harness, Options, start};
use serde_json::{Value, json};

/// The timeout of the one test about time: a slow openbilling is a 503 within it.
const TIMEOUT: Duration = Duration::from_millis(300);
/// Every other test is about the verdict, not the clock. A busy CI runner can take longer than `TIMEOUT` to answer
/// the first call over a fresh socket, which turned a refusal into a 503 (main, 2026-12-03), so they wait longer.
const PATIENT: Duration = Duration::from_secs(10);

/// The source as `main` builds it: no token source, the file's URL and timeout.
fn source(url: &str, timeout: Duration) -> Arc<dyn BudgetSource> {
    let billing = OpenBilling::new(Settings::new(url).timeout(timeout)).unwrap();
    Arc::new(OpenBillingBudget::new(Arc::new(billing), timeout))
}

async fn gateway(url: &str) -> Harness {
    gateway_with(url, PATIENT).await
}

async fn gateway_with(url: &str, timeout: Duration) -> Harness {
    start(Options {
        budget: Some((BudgetMode::Enforce, source(url, timeout))),
        ..Options::default()
    })
    .await
}

async fn call(harness: &Harness) -> (u16, Value) {
    let response = harness
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-json", "input": "hi"}),
        )
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

async fn assert_refused_before_the_provider(harness: &Harness, status: u16, code: &str) {
    let (have, body) = call(harness).await;
    assert_eq!(have, status, "{body}");
    assert_eq!(body["error"]["code"], code, "{body}");
    assert!(
        harness.stub.seen.lock().await.is_empty(),
        "a refused call never reaches the provider"
    );
}

#[tokio::test]
async fn allowed_passes_and_forwards_the_callers_edge_identity_with_no_token_and_no_currency() {
    let billing = FakeOpenBilling::start(AllowedScript::Allowed).await;
    let harness = gateway(&billing.url).await;
    let (status, body) = call(&harness).await;
    assert_eq!(status, 200, "{body}");
    let seen = billing.seen().await;
    assert_eq!(seen.len(), 1);
    // Headers mode: the edge's account id names the owner and the person acting; no token is sent.
    assert_eq!(seen[0].account_id.as_deref(), Some("acc_test"));
    assert_eq!(seen[0].edge_sub.as_deref(), Some("acc_test"));
    assert_eq!(seen[0].authorization, None, "no Authorization header");
    // The arguments equal the headers, and no currency: openbilling chooses it.
    let args = seen[0].body["args"].as_object().unwrap();
    assert_eq!(args["owner"], "acc_test");
    assert_eq!(args["member"], "acc_test");
    assert!(
        args.get("currency").is_none_or(Value::is_null),
        "no currency is sent: {}",
        seen[0].body
    );
    let usage = harness.usage.wait_for(1).await;
    assert_eq!(usage[0].account_id, "acc_test");
}

#[tokio::test]
async fn each_refusal_of_openbilling_is_a_402() {
    for check in ["balance", "debt_limit", "member_cap"] {
        let billing = FakeOpenBilling::start(AllowedScript::Refused(check)).await;
        let harness = gateway(&billing.url).await;
        assert_refused_before_the_provider(&harness, 402, "budget_exhausted").await;
    }
}

#[tokio::test]
async fn an_owner_with_no_account_is_a_402() {
    // openbilling has no account to choose a currency from: nothing to spend, a refusal and not a fault.
    let billing = FakeOpenBilling::start(AllowedScript::NoAccount).await;
    let harness = gateway(&billing.url).await;
    assert_refused_before_the_provider(&harness, 402, "budget_exhausted").await;
}

#[tokio::test]
async fn nothing_is_cached_a_refusal_holds_from_the_next_call() {
    let billing = FakeOpenBilling::start(AllowedScript::Allowed).await;
    let harness = gateway(&billing.url).await;
    assert_eq!(call(&harness).await.0, 200);
    billing.answer(AllowedScript::Refused("balance")).await;
    assert_eq!(call(&harness).await.0, 402);
    assert_eq!(billing.seen().await.len(), 2, "every call asks");
}

#[tokio::test]
async fn openbilling_unreachable_is_a_503() {
    // A port that was bound and released: nothing listens there.
    let url = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    };
    let harness = gateway(&url).await;
    assert_refused_before_the_provider(&harness, 503, "budget_unavailable").await;
}

#[tokio::test]
async fn an_error_of_openbilling_is_a_503_never_a_pass() {
    // 401 and 403: openbilling is not in its headers mode or refuses the headers (a deployment fault), still closed.
    for status in [500, 502, 503, 401, 403, 422] {
        let billing = FakeOpenBilling::start(AllowedScript::Status(status)).await;
        let harness = gateway(&billing.url).await;
        assert_refused_before_the_provider(&harness, 503, "budget_unavailable").await;
    }
}

#[tokio::test]
async fn a_slow_openbilling_is_a_503_within_the_timeout() {
    let billing = FakeOpenBilling::start(AllowedScript::SlowAllowed(5_000)).await;
    let harness = gateway_with(&billing.url, TIMEOUT).await;
    let started = Instant::now();
    assert_refused_before_the_provider(&harness, 503, "budget_unavailable").await;
    let took = started.elapsed();
    assert!(
        took < TIMEOUT + Duration::from_millis(700),
        "the call was held {took:?}, past the {TIMEOUT:?} timeout"
    );
}

#[tokio::test]
async fn an_answer_that_is_not_a_verdict_is_a_503() {
    for raw in [
        "not json",
        r#"{"allowed": "yes"}"#,
        "{}",
        // allowed and refused at once, and refused with no check: the verdict contradicts itself.
        r#"{"allowed": true, "refused": "balance", "balanceMicros": "0", "availableMicros": "0", "debtMicros": "0", "debtLimitMicros": null, "pastLimit": false, "memberSpentMicros": "0", "memberCapMicros": null, "memberRemainingMicros": null}"#,
        r#"{"allowed": false, "refused": null, "balanceMicros": "0", "availableMicros": "0", "debtMicros": "0", "debtLimitMicros": null, "pastLimit": false, "memberSpentMicros": "0", "memberCapMicros": null, "memberRemainingMicros": null}"#,
    ] {
        let billing = FakeOpenBilling::start(AllowedScript::Raw(raw)).await;
        let harness = gateway(&billing.url).await;
        assert_refused_before_the_provider(&harness, 503, "budget_unavailable").await;
    }
}

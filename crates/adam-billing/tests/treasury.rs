//! The adapter against a stand-in of adam-treasury's HTTP surface: what it sends (the token, the owner, the currency, a key
//! on every write) and how it reads the answers. The stand-in returns canned JSON in the shapes of adam-treasury's schema
//! (`schema/adam-treasury.cstack` of its SDK, at the pinned revision); it applies no rule.

use std::sync::Arc;

use adam_billing::{
    Allowed, Billing, BillingError, Caller, CreditSource, ErrorClass, LotKind, MeteredUsage,
    Settings, Stamp, Treasury,
};
use axum::{
    Router,
    extract::{Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::any,
};
use serde_json::{Value, json};
use tokio::sync::Mutex;

/// Method, URI, authorization, idempotency key, body.
type Seen = (String, String, Option<String>, Option<String>, Value);

/// The two headers of adam-treasury's headers mode, as sent: `x-account-id`, `x-edge-sub`.
type Edge = (Option<String>, Option<String>);

#[derive(Clone, Default)]
struct Stand {
    seen: Arc<Mutex<Vec<Seen>>>,
    edge: Arc<Mutex<Vec<Edge>>>,
    answers: Arc<Mutex<std::collections::BTreeMap<String, (u16, Value)>>>,
    delay_ms: Arc<std::sync::atomic::AtomicU64>,
}

impl Stand {
    async fn answer(&self, procedure: &str, status: u16, body: Value) {
        self.answers
            .lock()
            .await
            .insert(procedure.to_owned(), (status, body));
    }
    async fn seen(&self) -> Vec<Seen> {
        self.seen.lock().await.clone()
    }
    async fn edge(&self) -> Vec<Edge> {
        self.edge.lock().await.clone()
    }
}

async fn handle(State(stand): State<Stand>, request: Request) -> Response {
    let delay = stand.delay_ms.load(std::sync::atomic::Ordering::SeqCst);
    if delay > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
    }
    let (parts, body) = request.into_parts();
    let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let header = |name: &str| {
        parts
            .headers
            .get(name)
            .map(|v| v.to_str().unwrap().to_owned())
    };
    let path = parts.uri.path().to_owned();
    let key = path.rsplit('/').next().unwrap_or_default().to_owned();
    stand
        .edge
        .lock()
        .await
        .push((header("x-account-id"), header("x-edge-sub")));
    stand.seen.lock().await.push((
        parts.method.to_string(),
        parts.uri.to_string(),
        header("authorization"),
        header("idempotency-key"),
        body,
    ));
    let (status, body) = stand
        .answers
        .lock()
        .await
        .get(&key)
        .cloned()
        .unwrap_or((404, json!({"message": "no stand-in answer"})));
    (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response()
}

async fn serve(stand: &Stand) -> String {
    let app = Router::new()
        .fallback(any(handle))
        .with_state(stand.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

fn adapter(url: &str) -> Treasury {
    // The currencies are configuration: this deployment offers EXA and USD; an owner holds an account in each.
    Treasury::new(Settings::new(url).account(["EXA", "USD"], "main")).unwrap()
}

#[tokio::test]
async fn a_payment_is_settled_by_its_id_with_no_token_and_a_key() {
    let stand = Stand::default();
    stand.answer(
        "reconcilePayment",
        200,
        json!({"outcome": "credited", "accountId": "u1:main", "transaction": "tx-1", "replayed": false}),
    ).await;
    let billing = adapter(&serve(&stand).await);
    let settled = billing.settle_payment("pay_1").await.unwrap();
    assert_eq!(settled.transaction, "tx-1");
    assert!(!settled.replayed);
    let seen = stand.seen().await;
    assert_eq!(seen.len(), 1);
    let (method, uri, auth, key, body) = &seen[0];
    assert_eq!(method, "POST");
    assert!(uri.ends_with("/v1/$procs/reconcilePayment"), "{uri}");
    assert_eq!(auth.as_deref(), None, "a service sends no token");
    assert!(
        key.as_deref().is_some_and(|k| !k.is_empty()),
        "every write carries a key"
    );
    assert!(body.to_string().contains("pay_1"), "{body}");
}

#[test]
fn the_default_currency_is_usd_and_a_deployment_may_name_another() {
    assert_eq!(Settings::new("http://x").currencies, ["USD"]);
    assert_eq!(
        Settings::new("http://x")
            .account(["EXA", "USD"], "main")
            .currencies,
        ["EXA", "USD"]
    );
}

#[tokio::test]
async fn a_top_up_is_started_once_by_its_key_with_no_token_and_the_persons_stamp() {
    let stand = Stand::default();
    stand.answer(
        "startTopUp",
        200,
        json!({"payment": "pi_9", "status": "requires_action", "checkoutId": "cs_9", "checkoutUrl": "https://pay.example/cs_9"}),
    ).await;
    let billing = adapter(&serve(&stand).await);
    let started = billing
        .start_top_up(
            &Stamp::person("u1"),
            "ord_1",
            "u1",
            "EXA",
            5_000_000_000,
            "https://ok",
            "https://no",
        )
        .await
        .unwrap();
    assert_eq!(started.payment_id, "pi_9");
    assert_eq!(started.checkout_id, "cs_9");
    assert_eq!(
        started.checkout_url.as_deref(),
        Some("https://pay.example/cs_9")
    );
    let (method, uri, auth, key, body) = &stand.seen().await[0];
    assert_eq!(method, "POST");
    assert!(uri.ends_with("/v1/$procs/startTopUp"), "{uri}");
    assert_eq!(auth.as_deref(), None, "a service sends no token");
    assert_eq!(key.as_deref(), Some("adam-gateway:top-up:ord_1"));
    // A headers-mode adam-treasury holds the owner argument to the stamp; a token-mode one reads the token.
    assert_eq!(
        stand.edge().await[0],
        (Some("u1".to_owned()), Some("u1".to_owned()))
    );
    let body = body.to_string();
    for part in [
        "\"key\":\"ord_1\"",
        "\"owner\":\"u1\"",
        "\"currency\":\"EXA\"",
        "\"label\":\"main\"",
        "5000000000",
        "https://ok",
        "https://no",
    ] {
        assert!(body.contains(part), "{part} in {body}");
    }
}

/// The calls no person's request starts (opening an account, settling a payment or a refund, an operator's read) send no
/// stamp, even right after a call that sent one: a stamp is set on a client of the call's own, never on the shared one.
#[tokio::test]
async fn a_call_no_person_started_sends_no_stamp() {
    let stand = Stand::default();
    stand.answer(
        "startTopUp",
        200,
        json!({"payment": "pi_9", "status": "requires_action", "checkoutId": "cs_9", "checkoutUrl": "https://pay.example/cs_9"}),
    ).await;
    stand
        .answer(
            "openAccount",
            200,
            json!({"accountId": "u1:EXA:main", "replayed": true}),
        )
        .await;
    stand.answer(
        "reconcilePayment",
        200,
        json!({"outcome": "credited", "accountId": "u1:main", "transaction": "tx-1", "replayed": false}),
    ).await;
    stand.answer(
        "reconcileRefund",
        200,
        json!({"outcome": "reversed", "accountId": "u1:main", "transaction": "tx-r", "replayed": false}),
    ).await;
    stand.answer("listCredits", 200, json!([])).await;
    let billing = adapter(&serve(&stand).await);
    billing
        .start_top_up(
            &Stamp::person("u1"),
            "ord_1",
            "u1",
            "EXA",
            1,
            "https://ok",
            "https://no",
        )
        .await
        .unwrap();
    billing.open_account("u1", "EXA").await.unwrap();
    billing.settle_payment("pi_9").await.unwrap();
    billing.settle_refund("re_1").await.unwrap();
    billing
        .credits(&Caller::Service, "u1", "EXA")
        .await
        .unwrap();
    let edge = stand.edge().await;
    assert_eq!(edge.len(), 5, "{edge:?}");
    assert_eq!(edge[0], (Some("u1".to_owned()), Some("u1".to_owned())));
    for stamp in &edge[1..] {
        assert_eq!(stamp, &(None, None), "{edge:?}");
    }
    for (_, uri, auth, _, _) in stand.seen().await {
        assert_eq!(auth.as_deref(), None, "a service sends no token: {uri}");
    }
}

#[tokio::test]
async fn a_payment_that_is_not_paid_yet_books_nothing_and_says_so() {
    let stand = Stand::default();
    stand
        .answer(
            "reconcilePayment",
            200,
            json!({"outcome": "payment_not_settled", "replayed": false}),
        )
        .await;
    let billing = adapter(&serve(&stand).await);
    let error = billing.settle_payment("pay_1").await.unwrap_err();
    assert!(
        matches!(&error, BillingError::NotSettled(outcome) if outcome == "payment_not_settled")
    );
    assert_eq!(error.class(), ErrorClass::Conflict);
}

#[tokio::test]
async fn a_refund_is_a_reversal_and_a_payment_outcome_is_not_one() {
    let stand = Stand::default();
    stand.answer(
        "reconcileRefund",
        200,
        json!({"outcome": "reversed", "accountId": "u1:main", "transaction": "tx-r", "replayed": true}),
    ).await;
    let billing = adapter(&serve(&stand).await);
    let reversed = billing.settle_refund("re_1").await.unwrap();
    assert!(reversed.replayed);
    stand
        .answer(
            "reconcileRefund",
            200,
            json!({"outcome": "credited", "accountId": "a", "transaction": "t", "replayed": false}),
        )
        .await;
    assert!(billing.settle_refund("re_1").await.is_err());
}

#[tokio::test]
async fn a_mismatch_is_a_conflict_a_wrong_token_is_refused_and_a_5xx_is_unavailable() {
    let stand = Stand::default();
    let billing = adapter(&serve(&stand).await);
    for (status, class) in [
        (409, ErrorClass::Conflict),
        (403, ErrorClass::Refused),
        (401, ErrorClass::Refused),
        (503, ErrorClass::Unavailable),
    ] {
        stand
            .answer("reconcilePayment", status, json!({"message": "x"}))
            .await;
        let error = billing.settle_payment("pay_1").await.unwrap_err();
        assert_eq!(error.class(), class, "status {status}");
    }
}

#[tokio::test]
async fn a_refusal_carries_its_rule_name_and_nothing_else_of_the_text() {
    let stand = Stand::default();
    let billing = adapter(&serve(&stand).await);
    stand
        .answer(
            "openAccount",
            422,
            json!({"code": "VALIDATION", "message": "unknown_currency: a currency the operator has not named (EXA at http://secret.internal)"}),
        )
        .await;
    let error = billing.open_account("u1", "EXA").await.unwrap_err();
    assert_eq!(error.rule(), Some("unknown_currency"));
    assert_eq!(error.class(), ErrorClass::Invalid);
    let shown = format!("{error} {error:?}");
    assert!(
        !shown.contains("secret.internal") && !shown.contains("operator"),
        "{shown}"
    );
    // A body that is not a rule (a proxy's page) is no rule: nothing of it is kept.
    stand
        .answer(
            "openAccount",
            422,
            json!({"code": "VALIDATION", "message": "<html>Bad Gateway</html>"}),
        )
        .await;
    let error = billing.open_account("u1", "EXA").await.unwrap_err();
    assert_eq!(error.rule(), None);
    assert!(
        matches!(error, BillingError::Failed(ErrorClass::Invalid)),
        "{error:?}"
    );
    // A server fault never names a rule, even in the shape of one.
    stand
        .answer(
            "openAccount",
            503,
            json!({"code": "UNAVAILABLE", "message": "unavailable: later"}),
        )
        .await;
    let error = billing.open_account("u1", "EXA").await.unwrap_err();
    assert_eq!(error.rule(), None);
}

#[tokio::test]
async fn an_account_is_opened_for_its_owner_in_the_configured_currency() {
    let stand = Stand::default();
    stand
        .answer(
            "openAccount",
            200,
            json!({"accountId": "u1:main", "replayed": false}),
        )
        .await;
    let billing = adapter(&serve(&stand).await);
    let opened = billing.open_account("u1", "EXA").await.unwrap();
    assert_eq!(opened.account_id, "u1:main");
    let body = stand.seen().await[0].4.to_string();
    assert!(body.contains("\"owner\":\"u1\""), "{body}");
    assert!(body.contains("\"currency\":\"EXA\""), "{body}");
    assert!(body.contains("\"label\":\"main\""), "{body}");
}

#[tokio::test]
async fn a_person_reads_with_their_own_token_and_never_the_services() {
    let stand = Stand::default();
    stand
        .answer(
            "getBalance",
            200,
            json!([{
                "accountId": "u1:main", "label": "main", "currency": "EXA",
                "availableMicros": "300000000", "ownerAvailableMicros": "300000000",
                "debtMicros": "5000000", "netMicros": "295000000",
                "debtLimitMicros": null, "pastLimit": false
            }]),
        )
        .await;
    stand.answer(
        "lots",
        200,
        json!({"items": [{
            "lotId": "0b0f2c0e-2f64-4c5f-9a53-1d5d2f5b1e11", "accountId": "u1:main", "kind": "payment",
            "source": "payment", "creditId": "pay_1", "amount": "500000000", "remaining": "300000000",
            "expiresAt": null, "openedAt": "2026-11-01T10:00:00Z"
        }], "totalCount": 1, "pageInfo": {"hasNextPage": false, "hasPreviousPage": false}}),
    ).await;
    let billing = adapter(&serve(&stand).await);
    let balance = billing
        .balance(
            &Caller::Person {
                token: "person-token".to_owned(),
                stamp: Stamp::person("u1"),
            },
            "u1",
            "EXA",
        )
        .await
        .unwrap();
    assert_eq!(balance.available_micros, 300_000_000);
    assert_eq!(balance.debt_micros, 5_000_000);
    assert_eq!(balance.net_micros, 295_000_000);
    assert_eq!(balance.lots.len(), 1);
    assert_eq!(balance.lots[0].kind, LotKind::Payment);
    assert_eq!(balance.lots[0].credit_id.as_deref(), Some("pay_1"));
    // Both ways adam-treasury may check the person, on every call of the read (the balance and the lots): the token for a
    // token-mode adam-treasury, the stamp for a headers-mode one.
    for (_, _, auth, _, _) in stand.seen().await {
        assert_eq!(auth.as_deref(), Some("Bearer person-token"));
    }
    let stamps = stand.edge().await;
    assert_eq!(stamps.len(), 2, "{stamps:?}");
    for stamp in stamps {
        assert_eq!(stamp, (Some("u1".to_owned()), Some("u1".to_owned())));
    }
}

#[tokio::test]
async fn an_owner_treasury_has_never_seen_reads_as_zero() {
    let stand = Stand::default();
    stand.answer("getBalance", 200, json!([])).await;
    let billing = adapter(&serve(&stand).await);
    let balance = billing
        .balance(&Caller::Service, "nobody", "EXA")
        .await
        .unwrap();
    assert_eq!(
        (
            balance.available_micros,
            balance.debt_micros,
            balance.net_micros
        ),
        (0, 0, 0)
    );
    assert!(balance.accounts.is_empty() && balance.lots.is_empty());
}

#[tokio::test]
async fn credits_are_listed_with_their_source_and_an_unknown_source_is_refused_not_guessed() {
    let stand = Stand::default();
    let row = |source: &str| {
        json!({
            "source": source, "creditId": "pay_1", "accountId": "u1:main", "label": "main",
            "amountMicros": "100000000", "expiresAt": null, "bookedAt": "2026-11-02T08:00:00Z"
        })
    };
    stand
        .answer(
            "listCredits",
            200,
            json!([row("payment"), row("adjustment")]),
        )
        .await;
    let billing = adapter(&serve(&stand).await);
    let credits = billing
        .credits(&Caller::Service, "u1", "EXA")
        .await
        .unwrap();
    assert_eq!(credits[0].source, CreditSource::Payment);
    assert_eq!(credits[1].source, CreditSource::Adjustment);
    stand
        .answer("listCredits", 200, json!([row("barter")]))
        .await;
    assert!(
        billing
            .credits(&Caller::Service, "u1", "EXA")
            .await
            .is_err()
    );
}

#[test]
fn a_bad_url_is_refused_at_construction() {
    assert!(Treasury::new(Settings::new("not a url")).is_err());
    assert!(Treasury::new(Settings::new("ftp://x")).is_err());
}

#[tokio::test]
async fn a_call_that_takes_too_long_is_unavailable_not_a_hang() {
    let stand = Stand::default();
    stand.answer("getBalance", 200, json!([])).await;
    stand
        .delay_ms
        .store(2_000, std::sync::atomic::Ordering::SeqCst);
    let mut settings = Settings::new(serve(&stand).await).account(["EXA"], "main");
    settings.timeout = std::time::Duration::from_millis(200);
    let billing = Treasury::new(settings).unwrap();
    let error = billing
        .balance(&Caller::Service, "u1", "EXA")
        .await
        .unwrap_err();
    assert_eq!(error.class(), ErrorClass::Unavailable);
}

#[tokio::test]
async fn one_owner_has_an_account_per_currency_and_a_currency_not_offered_is_refused_before_any_call()
 {
    let stand = Stand::default();
    stand
        .answer(
            "openAccount",
            200,
            json!({"accountId": "u1:USD:main", "replayed": false}),
        )
        .await;
    let billing = adapter(&serve(&stand).await);
    billing.open_account("u1", "EXA").await.unwrap();
    billing.open_account("u1", "USD").await.unwrap();
    let seen = stand.seen().await;
    assert_eq!(seen.len(), 2);
    let (exa, usd) = (seen[0].4.to_string(), seen[1].4.to_string());
    assert!(
        exa.contains("\"accountId\":\"u1:EXA:main\"") && exa.contains("\"currency\":\"EXA\""),
        "{exa}"
    );
    assert!(
        usd.contains("\"accountId\":\"u1:USD:main\"") && usd.contains("\"currency\":\"USD\""),
        "{usd}"
    );

    let error = billing
        .balance(&Caller::Service, "u1", "EUR")
        .await
        .unwrap_err();
    assert!(matches!(error, BillingError::BadValue(_)), "{error:?}");
    let error = billing
        .start_top_up(
            &Stamp::person("u1"),
            "k",
            "u1",
            "EUR",
            1,
            "https://ok",
            "https://no",
        )
        .await
        .unwrap_err();
    assert!(matches!(error, BillingError::BadValue(_)), "{error:?}");
    assert_eq!(stand.seen().await.len(), 2, "nothing was sent for EUR");
    assert_eq!(billing.currencies(), ["EXA", "USD"]);
}

/// `getAllowed`'s answer, in the shape of adam-treasury's `AllowedRow` (amounts are decimal strings).
fn allowed_row(allowed: bool, refused: Option<&str>) -> serde_json::Value {
    json!({
        "allowed": allowed, "refused": refused,
        "balanceMicros": "0", "availableMicros": "0", "debtMicros": "0", "debtLimitMicros": null,
        "pastLimit": false, "memberSpentMicros": "0", "memberCapMicros": null, "memberRemainingMicros": null
    })
}

#[tokio::test]
async fn allowed_asks_get_allowed_with_no_token_and_reads_the_verdict() {
    let stand = Stand::default();
    stand
        .answer("getAllowed", 200, allowed_row(true, None))
        .await;
    let billing = adapter(&serve(&stand).await);
    assert_eq!(
        billing
            .allowed(&Caller::Service, "u1", Some("EXA"), "u1")
            .await
            .unwrap(),
        Allowed::Yes
    );
    let seen = stand.seen().await;
    let (method, uri, auth, key, body) = &seen[0];
    assert_eq!(method, "POST");
    assert!(uri.ends_with("/v1/$procs/getAllowed"), "{uri}");
    assert_eq!(auth.as_deref(), None, "a service sends no token");
    assert!(key.is_none(), "a read carries no key");
    assert_eq!(
        body,
        &json!({"args": {"owner": "u1", "currency": "EXA", "member": "u1"}})
    );

    stand
        .answer("getAllowed", 200, allowed_row(false, Some("balance")))
        .await;
    assert_eq!(
        billing
            .allowed(&Caller::Service, "u1", Some("EXA"), "u1")
            .await
            .unwrap(),
        Allowed::Refused("balance".to_owned())
    );
}

#[tokio::test]
async fn an_allowed_answer_that_contradicts_itself_is_not_a_verdict() {
    let stand = Stand::default();
    let billing = adapter(&serve(&stand).await);
    for (allowed, refused) in [
        (true, Some("balance")),
        (false, None),
        (false, Some("Not A Word")),
    ] {
        stand
            .answer("getAllowed", 200, allowed_row(allowed, refused))
            .await;
        let error = billing
            .allowed(&Caller::Service, "u1", Some("EXA"), "u1")
            .await
            .unwrap_err();
        assert!(
            matches!(error, BillingError::BadValue(_)),
            "{allowed} {refused:?}: {error:?}"
        );
    }
    stand
        .answer("getAllowed", 200, json!({"allowed": "yes"}))
        .await;
    assert!(
        billing
            .allowed(&Caller::Service, "u1", Some("EXA"), "u1")
            .await
            .is_err(),
        "an answer that does not parse is an error, never a verdict"
    );
}

fn edge(owner: &str, subject: &str) -> Caller {
    Caller::Edge(Stamp {
        owner: owner.to_owned(),
        subject: subject.to_owned(),
    })
}

#[tokio::test]
async fn allowed_for_the_edge_sends_its_headers_no_token_and_no_currency() {
    let stand = Stand::default();
    let mut row = allowed_row(true, None);
    row["currency"] = json!("EXA");
    row["accountId"] = json!("u1:EXA:main");
    stand.answer("getAllowed", 200, row).await;
    let billing = adapter(&serve(&stand).await);
    assert_eq!(
        billing
            .allowed(&edge("u1", "u1"), "u1", None, "u1")
            .await
            .unwrap(),
        Allowed::Yes
    );
    let seen = stand.seen().await;
    let (_, uri, auth, _, body) = &seen[0];
    assert!(uri.ends_with("/v1/$procs/getAllowed"), "{uri}");
    assert_eq!(auth, &None, "headers mode: no token is sent");
    let args = body["args"].as_object().unwrap();
    assert_eq!(args["owner"], "u1");
    assert_eq!(args["member"], "u1");
    assert!(
        args.get("currency").is_none_or(Value::is_null),
        "adam-treasury chooses the currency: {body}"
    );
    assert_eq!(
        stand.edge().await[0],
        (Some("u1".to_owned()), Some("u1".to_owned()))
    );
    // The service's own calls carry neither header: the edge's never leak onto the shared client.
    stand
        .answer("getAllowed", 200, allowed_row(true, None))
        .await;
    billing
        .allowed(&Caller::Service, "u1", Some("EXA"), "u1")
        .await
        .unwrap();
    assert_eq!(stand.edge().await[1], (None, None));
}

#[tokio::test]
async fn an_owner_with_no_account_is_refused_when_treasury_chooses_the_currency() {
    let stand = Stand::default();
    stand
        .answer(
            "getAllowed",
            422,
            json!({"code": "VALIDATION", "message": "unknown_account: the owner has no account"}),
        )
        .await;
    let billing = adapter(&serve(&stand).await);
    assert_eq!(
        billing
            .allowed(&edge("u1", "u1"), "u1", None, "u1")
            .await
            .unwrap(),
        Allowed::Refused("unknown_account".to_owned())
    );
    // With a currency given, the same answer is a refusal of the call, not a verdict.
    let error = billing
        .allowed(&Caller::Service, "u1", Some("EXA"), "u1")
        .await
        .unwrap_err();
    assert_eq!(error.rule(), Some("unknown_account"), "{error:?}");
}

#[tokio::test]
async fn an_id_that_is_not_a_header_value_is_refused_before_treasury_is_asked() {
    let stand = Stand::default();
    let billing = adapter(&serve(&stand).await);
    let error = billing
        .allowed(&edge("u 1", "u1"), "u 1", None, "u1")
        .await
        .unwrap_err();
    assert!(matches!(error, BillingError::BadValue(_)), "{error:?}");
    assert!(stand.seen().await.is_empty());
}

fn metered(id: &str, meter: &str, quantity: i64) -> MeteredUsage {
    MeteredUsage {
        event_id: id.to_owned(),
        owner: "u1".to_owned(),
        member: "u1".to_owned(),
        budget: None,
        meter: meter.to_owned(),
        quantity,
        dimensions: vec![("model".to_owned(), "m1".to_owned())],
        occurred_at: "2026-12-03T10:00:00Z".parse().unwrap(),
    }
}

#[tokio::test]
async fn usage_is_recorded_raw_with_the_persons_headers_no_token_no_currency_and_a_key() {
    let stand = Stand::default();
    stand
        .answer(
            "recordRawUsage",
            200,
            json!({"accepted": 2, "replayed": 1, "answers": []}),
        )
        .await;
    let billing = adapter(&serve(&stand).await);
    let events = [
        metered("e1:input", "tokens.input", 900),
        metered("e1:output", "tokens.output", 64),
        metered("e1:cached", "tokens.cached", 100),
    ];
    let recorded = billing
        .record_usage(&edge("u1", "u1"), &events)
        .await
        .unwrap();
    assert_eq!((recorded.accepted, recorded.replayed), (2, 1));
    let seen = stand.seen().await;
    assert_eq!(seen.len(), 1, "one call for the whole batch");
    let (method, uri, auth, key, body) = &seen[0];
    assert_eq!(method, "POST");
    assert!(uri.ends_with("/v1/$procs/recordRawUsage"), "{uri}");
    assert_eq!(auth, &None, "headers mode: no token is sent");
    assert_eq!(
        key.as_deref(),
        Some("adam-gateway:record-usage:e1:input"),
        "the key is the first event's id, so a retry of the same bytes is the same key"
    );
    let sent = body["args"]["events"].as_array().unwrap();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0]["eventId"], "e1:input");
    assert_eq!(sent[0]["owner"], "u1");
    assert_eq!(sent[0]["member"], "u1");
    assert_eq!(sent[0]["meter"], "tokens.input");
    assert_eq!(sent[0]["quantity"], "900");
    assert_eq!(
        sent[0]["dimensions"],
        json!([{"key": "model", "value": "m1"}])
    );
    assert!(
        sent[0].get("currency").is_none_or(Value::is_null),
        "adam-treasury chooses the currency: {body}"
    );
    assert_eq!(
        stand.edge().await[0],
        (Some("u1".to_owned()), Some("u1".to_owned()))
    );
}

#[tokio::test]
async fn a_sender_with_its_own_key_prefix_sends_that_key_and_the_live_key_is_unchanged() {
    let stand = Stand::default();
    stand
        .answer(
            "recordRawUsage",
            200,
            json!({"accepted": 1, "replayed": 0, "answers": []}),
        )
        .await;
    let billing = adapter(&serve(&stand).await);
    let events = [metered("e7:input", "tokens.input", 5)];
    billing
        .record_usage_keyed(
            &edge("u1", "u1"),
            &events,
            "adam-gateway:reconcile:2026-12-05:",
        )
        .await
        .unwrap();
    billing
        .record_usage(&edge("u1", "u1"), &events)
        .await
        .unwrap();
    let seen = stand.seen().await;
    assert_eq!(
        seen[0].3.as_deref(),
        Some("adam-gateway:reconcile:2026-12-05:e7:input")
    );
    assert_eq!(
        seen[1].3.as_deref(),
        Some("adam-gateway:record-usage:e7:input"),
        "the live debit's key, byte for byte"
    );
}

#[tokio::test]
async fn no_events_is_no_call() {
    let stand = Stand::default();
    let billing = adapter(&serve(&stand).await);
    let recorded = billing.record_usage(&edge("u1", "u1"), &[]).await.unwrap();
    assert_eq!((recorded.accepted, recorded.replayed), (0, 0));
    assert!(stand.seen().await.is_empty());
}

#[tokio::test]
async fn an_unpriced_meter_is_a_refusal_that_retrying_does_not_change_and_a_5xx_is_unavailable() {
    let stand = Stand::default();
    let billing = adapter(&serve(&stand).await);
    let events = [metered("e2:input", "tokens.input", 1)];
    stand
        .answer(
            "recordRawUsage",
            422,
            json!({"code": "VALIDATION", "message": "unpriced_meter: no price for the meter in a currency"}),
        )
        .await;
    let refused = billing
        .record_usage(&edge("u1", "u1"), &events)
        .await
        .unwrap_err();
    assert_eq!(refused.rule(), Some("unpriced_meter"));
    assert_eq!(refused.class(), ErrorClass::Invalid);
    stand
        .answer(
            "recordRawUsage",
            503,
            json!({"code": "UNAVAILABLE", "message": "down"}),
        )
        .await;
    let down = billing
        .record_usage(&edge("u1", "u1"), &events)
        .await
        .unwrap_err();
    assert_eq!(down.class(), ErrorClass::Unavailable);
}

fn terms() -> adam_billing::BudgetTerms {
    adam_billing::BudgetTerms {
        budget: "b1".to_owned(),
        owner: "owner".to_owned(),
        currency: "EXA".to_owned(),
        revision: 7,
        cap_micros: 5_000_000,
        member_cap_micros: Some(1_000_000),
        reference: "ref".to_owned(),
    }
}

#[tokio::test]
async fn a_budget_is_set_with_its_terms_the_owners_headers_and_a_key() {
    let stand = Stand::default();
    stand
        .answer("setBudget", 200, json!({"replayed": false}))
        .await;
    let billing = adapter(&serve(&stand).await);
    let replayed = billing
        .set_budget(&edge("owner", "owner"), &terms())
        .await
        .unwrap();
    assert!(!replayed);
    let seen = stand.seen().await;
    let (_, uri, _, key, body) = &seen[0];
    assert!(uri.ends_with("/v1/$procs/setBudget"), "{uri}");
    assert!(key.is_some());
    assert_eq!(
        body["args"],
        json!({"budget": "b1", "owner": "owner", "currency": "EXA", "revision": "7", "capMicros": "5000000",
               "memberCapMicros": "1000000", "reference": "ref"})
    );
    assert_eq!(
        stand.edge().await[0],
        (Some("owner".to_owned()), Some("owner".to_owned()))
    );
    // An older revision is a conflict that names its rule.
    stand
        .answer(
            "setBudget",
            409,
            json!({"code": "CONFLICT", "message": "budget_revision: the budget is at a higher revision"}),
        )
        .await;
    let error = billing
        .set_budget(&edge("owner", "owner"), &terms())
        .await
        .unwrap_err();
    assert_eq!(error.class(), ErrorClass::Conflict);
    assert_eq!(error.rule(), Some("budget_revision"));
}

#[tokio::test]
async fn a_budgets_verdict_is_asked_for_a_member_and_read_as_a_word() {
    let stand = Stand::default();
    let row = |allowed: bool, refused: Option<&str>| {
        json!({"allowed": allowed, "refused": refused, "spentMicros": "1", "capMicros": "2",
               "memberSpentMicros": "1", "memberCapMicros": null})
    };
    let billing = adapter(&serve(&stand).await);
    let question = adam_billing::BudgetQuestion {
        budget: "b1".to_owned(),
        owner: "owner".to_owned(),
        currency: "EXA".to_owned(),
        revision: 7,
        reference: "ref".to_owned(),
        member: "u1".to_owned(),
    };
    for (allowed, refused, want) in [
        (true, None, Allowed::Yes),
        (
            false,
            Some("budget_cap"),
            Allowed::Refused("budget_cap".to_owned()),
        ),
    ] {
        stand
            .answer("getBudgetAllowed", 200, row(allowed, refused))
            .await;
        let answer = billing
            .budget_allowed(&edge("owner", "u1"), &question)
            .await
            .unwrap();
        assert_eq!(answer, want);
    }
    // An answer that contradicts itself is no verdict.
    stand
        .answer("getBudgetAllowed", 200, row(false, None))
        .await;
    assert!(
        billing
            .budget_allowed(&edge("owner", "u1"), &question)
            .await
            .is_err()
    );
    let (_, _, _, _, body) = &stand.seen().await[0];
    assert_eq!(
        body["args"],
        json!({"budget": "b1", "owner": "owner", "currency": "EXA", "revision": "7", "reference": "ref", "member": "u1"})
    );
    assert_eq!(
        stand.edge().await[0],
        (Some("owner".to_owned()), Some("u1".to_owned()))
    );
}

#[tokio::test]
async fn a_budgets_month_is_read_per_member() {
    let stand = Stand::default();
    stand
        .answer(
            "getBudgetUsage",
            200,
            json!([{"member": "u1", "amountMicros": "20"}, {"member": "u2", "amountMicros": "3"}]),
        )
        .await;
    let billing = adapter(&serve(&stand).await);
    let month = adam_billing::BudgetMonth {
        budget: "b1".to_owned(),
        owner: "owner".to_owned(),
        currency: "EXA".to_owned(),
        year: 2026,
        month: 12,
    };
    let spends = billing
        .budget_usage(&edge("owner", "owner"), &month)
        .await
        .unwrap();
    assert_eq!(
        spends
            .iter()
            .map(|s| (s.member.as_str(), s.amount_micros))
            .collect::<Vec<_>>(),
        [("u1", 20), ("u2", 3)]
    );
    assert_eq!(stand.seen().await[0].4["args"]["month"], 12);
}

#[tokio::test]
async fn a_use_on_a_budget_names_the_budget_and_its_currency() {
    let stand = Stand::default();
    stand
        .answer(
            "recordRawUsage",
            200,
            json!({"accepted": 1, "replayed": 0, "answers": []}),
        )
        .await;
    let billing = adapter(&serve(&stand).await);
    let mut event = metered("e1:input", "tokens.input", 9);
    event.owner = "owner".to_owned();
    event.budget = Some(adam_billing::BudgetSpend {
        budget: "b1".to_owned(),
        currency: "EXA".to_owned(),
    });
    billing
        .record_usage(&edge("owner", "u1"), &[event])
        .await
        .unwrap();
    let sent = &stand.seen().await[0].4["args"]["events"][0];
    assert_eq!(
        (
            &sent["budget"],
            &sent["currency"],
            &sent["owner"],
            &sent["member"]
        ),
        (&json!("b1"), &json!("EXA"), &json!("owner"), &json!("u1"))
    );
}

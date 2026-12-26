//! A call on a person's own model (ADR 0137, amendment 2: "what a run sees" and "the daily cap"), through the front doors, against
//! a fake provider on a local port. No real provider is called and no real key exists.
//!
//! The security tests are marked `SECURITY` in their names' comments: who may call, no fallback, the cap, the count, no charge,
//! the key in no output, a `forget` and a new version during a call.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;
#[path = "support/own_calls.rs"]
mod own_calls_common;

use std::sync::atomic::Ordering;
use std::time::Duration;

use adam_gateway::catalogue::Billing;
use adam_gateway::own_keys::OwnProvider;
use adam_gateway::own_keys::directory::{KeyState, OwnKeyDirectory};
use common::Options;
use own_calls_common::*;
use serde_json::{Value, json};

const RESPONSES: &str = "/openai/v1/responses";
const CHAT: &str = "/openai/v1/chat/completions";
const MESSAGES: &str = "/anthropic/v1/messages";

fn clean(what: &str, text: &str) {
    for word in ["PLANTED", "Incorrect API key", "insufficient_quota"] {
        assert!(!text.contains(word), "{what} holds `{word}`: {text}");
    }
}

/// SECURITY. The owner's call runs on the owner's key, at the provider's host, with nothing of the caller's; it is counted; and
/// it costs nothing: no debit, for a whole answer and for a stream.
#[tokio::test]
async fn the_owners_call_runs_on_their_key_and_the_platform_charges_nothing() {
    let r = rig().await;
    for stream in [false, true] {
        let before = r.fake.hits();
        let reply = r.responses(&name(OwnProvider::Openai, "ok"), stream).await;
        assert_eq!(reply.status, 200, "{}", reply.text);
        assert_eq!(r.fake.hits(), before + 1);
    }
    let seen = r.fake.seen.lock().await.clone();
    assert_eq!(seen.len(), 2);
    for one in &seen {
        assert_eq!(one.path, "/v1/responses");
        assert_eq!(
            one.authorization.as_deref(),
            Some(&*format!("Bearer {KEY}"))
        );
        // The provider's own id, not the chat name.
        assert_eq!(one.body["model"], "ok");
        // Nothing of the caller, nothing of the platform, no trace id.
        for (name, value) in &one.headers {
            for banned in [
                "x-edge",
                "x-account",
                "x-person",
                "traceparent",
                "tracestate",
                "openai-beta",
            ] {
                assert!(!name.starts_with(banned), "{name}: {value}");
            }
            assert!(!value.contains(ALICE) || name == "host", "{name}: {value}");
        }
    }
    // Counted: the provider's own total, per call, for the day and for the month's meter.
    assert_eq!(r.wait_day_tokens(OwnProvider::Openai, 300).await, 300);
    let served = r.dir.served(ALICE, "2026-12").await.unwrap();
    assert_eq!(served.get("own.openai.ok"), Some(&300));
    // A usage event in tokens, marked as costing nothing, and no debit.
    let events = r.usage(2).await;
    for event in &events {
        assert_eq!(event.billing, Billing::NoCharge);
        assert_eq!(event.provider, "own:openai");
        assert_eq!(
            (
                event.prompt_tokens,
                event.completion_tokens,
                event.total_tokens
            ),
            (100, 50, 150)
        );
        let line = serde_json::to_value(event).unwrap();
        assert_eq!(line["billing"], "none");
    }
    assert_eq!(r.debited().await, 0, "an own call is never debited");

    // The control: a platform model is debited on the same gateway, whatever name, header or body says otherwise.
    for extra in [
        json!({"model": "m-json", "input": "hi"}),
        json!({"model": "m-json", "input": "hi", "billing": "none", "metadata": {"billing": "none", "own": true}}),
        json!({"model": "m-json", "input": "hi", "user": "own.openai.ok"}),
    ] {
        let before = r.debited().await;
        let reply = r
            .harness
            .post(RESPONSES, &extra)
            .header("x-billing", "none")
            .header("x-own-key", "1")
            .header("x-edge-sub", ALICE)
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), 200);
        let _ = reply.bytes().await;
        for _ in 0..100 {
            if r.debited().await > before {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            r.debited().await > before,
            "a platform call must be debited: {extra}"
        );
    }
    let events = r.log.wait_for(5).await;
    assert!(events[2..].iter().all(|e| e.billing == Billing::Priced));
}

/// SECURITY. The no-charge rule at the point where the debit is made: an event of a call that costs nothing makes no batch,
/// and the reconciler skips its record. A record with no word about it is charged.
#[tokio::test]
async fn a_call_that_costs_nothing_has_no_debit_batch_and_no_reconciled_debit() {
    use adam_gateway::debit::{Batch, Call};
    let call = |billing| Call {
        project: None,
        event_id: "e",
        account_id: "a",
        model: "m",
        prompt_tokens: 10,
        completion_tokens: 5,
        cached_tokens: 0,
        cache_write_tokens: 0,
        billed_seconds: 0,
        input_chars: 0,
        streamed: false,
        billing,
    };
    let now = chrono::Utc::now();
    assert!(Batch::for_call(&call(Billing::Priced), now, false).is_some());
    assert!(Batch::for_call(&call(Billing::NoCharge), now, false).is_none());
    assert!(Batch::for_call(&call(Billing::NoCharge), now, true).is_none());

    let record = |billing: Option<&str>| {
        let mut attributes = vec![
            json!({"key": "event_id", "value": {"stringValue": "e1"}}),
            json!({"key": "account_id", "value": {"stringValue": "a"}}),
            json!({"key": "model", "value": {"stringValue": "m"}}),
            json!({"key": "prompt_tokens", "value": {"intValue": "10"}}),
            json!({"key": "completion_tokens", "value": {"intValue": "5"}}),
            json!({"key": "occurred_at", "value": {"stringValue": "2026-12-22T10:00:00Z"}}),
        ];
        if let Some(word) = billing {
            attributes.push(json!({"key": "billing", "value": {"stringValue": word}}));
        }
        json!({"resourceLogs": [{"scopeLogs": [{"logRecords": [{"attributes": attributes,
            "timeUnixNano": "1790000000000000000"}]}]}]})
        .to_string()
    };
    let read = |text: String| match adam_gateway::reconcile::read_records(text.as_bytes())
        .unwrap()
        .remove(0)
    {
        adam_gateway::reconcile::Read::Usage(record) => record,
        adam_gateway::reconcile::Read::Other => panic!("not a usage record"),
    };
    assert!(read(record(Some("none"))).batch(false).is_none());
    assert!(read(record(None)).batch(false).is_some());
    // Any other word is not "none": charged.
    assert!(read(record(Some("free"))).batch(false).is_some());
}

/// Each of the seven providers: the key at its own host, in its own header, on its own path; and the count.
#[tokio::test]
async fn each_provider_gets_the_key_in_its_own_form_on_its_own_path() {
    let r = rig().await;
    let cases = [
        (OwnProvider::Openai, "/v1/responses", false),
        (OwnProvider::Anthropic, "/v1/messages", true),
        (OwnProvider::Openrouter, "/api/v1/chat/completions", false),
        (
            OwnProvider::Fireworks,
            "/inference/v1/chat/completions",
            false,
        ),
        (OwnProvider::Together, "/v1/chat/completions", false),
        (OwnProvider::Mistral, "/v1/chat/completions", false),
    ];
    for (provider, path, x_api_key) in cases {
        r.vault.put(VID, provider, 1, KEY).await;
        r.dir
            .put(ALICE, provider, &entry(provider, &["ok"], 1, None))
            .await
            .unwrap();
        let before = r.fake.seen.lock().await.len();
        let reply = r.responses(&name(provider, "ok"), false).await;
        assert_eq!(reply.status, 200, "{}: {}", provider.id(), reply.text);
        let seen = r.fake.seen.lock().await.clone();
        let one = &seen[before];
        assert_eq!(one.path, path, "{}", provider.id());
        if x_api_key {
            assert_eq!(one.api_key.as_deref(), Some(KEY));
            assert_eq!(one.authorization, None);
        } else {
            assert_eq!(
                one.authorization.as_deref(),
                Some(&*format!("Bearer {KEY}"))
            );
            assert_eq!(one.api_key, None);
        }
        assert_eq!(
            r.wait_day_tokens(provider, 150).await,
            150,
            "{}",
            provider.id()
        );
    }
    // DeepInfra is off until its check has been tried with a real key: not callable, though a person's directory holds it.
    r.vault.put(VID, OwnProvider::Deepinfra, 1, KEY).await;
    r.dir
        .put(
            ALICE,
            OwnProvider::Deepinfra,
            &entry(OwnProvider::Deepinfra, &["ok"], 1, None),
        )
        .await
        .unwrap();
    let hits = r.fake.hits();
    let off = r
        .responses(&name(OwnProvider::Deepinfra, "ok"), false)
        .await;
    assert_eq!(off.status, 404);
    assert_eq!(r.fake.hits(), hits);
    assert_eq!(r.debited().await, 0);
}

/// The Chat Completions door and Anthropic's Messages door serve an own model too, and charge nothing; the doors that cannot
/// serve one refuse it clearly.
#[tokio::test]
async fn the_other_front_doors_serve_or_refuse_clearly() {
    // A response store, so that `background` reaches the refusal of the own model and not the refusal of a missing store.
    let r = with_store().await;
    let model = name(OwnProvider::Openai, "ok");
    let chat = r
        .call_at(
            CHAT,
            ALICE,
            ALICE,
            &json!({"model": model, "messages": [{"role": "user", "content": "hi"}]}),
        )
        .await;
    assert_eq!(chat.status, 200, "{}", chat.text);
    let messages = r
        .call_at(
            MESSAGES,
            ALICE,
            ALICE,
            &json!({"model": model, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}),
        )
        .await;
    assert_eq!(messages.status, 200, "{}", messages.text);
    // Streamed on both.
    let chat = r
        .call_at(CHAT, ALICE, ALICE, &json!({"model": model, "stream": true, "messages": [{"role": "user", "content": "hi"}]}))
        .await;
    assert_eq!(chat.status, 200, "{}", chat.text);
    let messages = r
        .call_at(
            MESSAGES,
            ALICE,
            ALICE,
            &json!({"model": model, "stream": true, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}),
        )
        .await;
    assert_eq!(messages.status, 200, "{}", messages.text);
    assert_eq!(r.wait_day_tokens(OwnProvider::Openai, 600).await, 600);
    assert_eq!(r.usage(4).await.len(), 4);
    assert_eq!(r.debited().await, 0);
    // The compact route is the same steps with a summarising call.
    let compact = r
        .call_at(
            "/openai/v1/responses/compact",
            ALICE,
            ALICE,
            &json!({"model": model, "input": "hello there"}),
        )
        .await;
    assert_eq!(compact.status, 200, "{}", compact.text);
    assert_eq!(r.debited().await, 0);

    // The doors that cannot: background, the input token count.
    let hits = r.fake.hits();
    let background = r
        .call_at(
            RESPONSES,
            ALICE,
            ALICE,
            &json!({"model": model, "input": "hi", "background": true}),
        )
        .await;
    assert_eq!(
        (
            background.status,
            background.json()["error"]["code"].clone()
        ),
        (400, json!("own_model_unsupported"))
    );
    let count = r
        .call_at(
            "/openai/v1/responses/input_tokens",
            ALICE,
            ALICE,
            &json!({"model": model, "input": "hi"}),
        )
        .await;
    assert_eq!(
        (count.status, count.json()["error"]["code"].clone()),
        (400, json!("own_model_unsupported"))
    );
    assert_eq!(r.fake.hits(), hits, "a refused door asks no provider");
    // And for another person the same doors say what an unknown name gets.
    let other = r
        .call_at(
            "/openai/v1/responses/input_tokens",
            "bob",
            "bob",
            &json!({"model": model, "input": "hi"}),
        )
        .await;
    assert_eq!(other.status, 404);
}

/// SECURITY. Only the verified person who owns the name. Another person, an organisation's account, a call on the edge's
/// identity headers and a call with no identity all get exactly what an unknown name gets, on every door, and touch neither the
/// vault nor the provider.
#[tokio::test]
async fn nobody_else_can_call_the_name_on_any_door() {
    let signed = rig().await;
    // The edge's path, on an identity that even gives the person: the call path itself refuses.
    let edge = rig_with(
        Duration::from_secs(60),
        Options {
            identity: Some(std::sync::Arc::new(PersonOnEdge)),
            ..Options::default()
        },
        false,
    )
    .await;
    let model = name(OwnProvider::Openai, "ok");
    let unknown = name(OwnProvider::Openai, "nothing");
    let shape = |door: &str, model: &str| match door {
        CHAT => json!({"model": model, "messages": [{"role": "user", "content": "hi"}]}),
        MESSAGES => {
            json!({"model": model, "max_tokens": 8, "messages": [{"role": "user", "content": "hi"}]})
        }
        _ => json!({"model": model, "input": "hi"}),
    };
    for door in [RESPONSES, CHAT, MESSAGES] {
        for (rig, who, account, sub) in [
            (&signed, "another person", "bob", "bob"),
            (
                &signed,
                "an organisation spent by the owner",
                "an-organisation",
                ALICE,
            ),
            (&signed, "the owner's account, another sub", ALICE, "bob"),
            (&edge, "the owner on the edge's headers", ALICE, ALICE),
        ] {
            let asked = rig.call_at(door, account, sub, &shape(door, &model)).await;
            let nothing = rig
                .call_at(door, account, sub, &shape(door, &unknown))
                .await;
            assert_eq!(asked.status, 404, "{door} {who}: {}", asked.text);
            assert_eq!(nothing.status, 404);
            assert_eq!(
                asked.text.replace(&model, "<name>"),
                nothing.text.replace(&unknown, "<name>"),
                "{door} {who}"
            );
            assert_eq!(rig.vault.reads(), 0, "{door} {who}: the key was read");
            assert_eq!(rig.fake.hits(), 0, "{door} {who}: a provider was asked");
        }
    }
    // No identity at all.
    let anonymous = signed
        .harness
        .client
        .post(format!("{}{RESPONSES}", signed.harness.base))
        .json(&json!({"model": model, "input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);
    assert_eq!(signed.vault.reads(), 0);
}

/// SECURITY. No fallback, ever: each failure is one class of the contract with a fixed sentence, never the provider's words, and
/// the platform's own provider is never asked. The provider's 401 marks the key refused.
#[tokio::test]
async fn no_failure_falls_back_to_a_platform_key_or_model() {
    let r = rig().await;
    *r.fake.retry_after.lock().await = Some("17".to_owned());
    let platform_before = r.harness.stub.seen.lock().await.len();
    let ask = |id: &'static str| {
        let name = name(OwnProvider::Openai, id);
        let r = &r;
        async move { r.responses(&name, false).await }
    };

    let limited = ask("e429").await;
    assert_eq!(limited.status, 429);
    assert_eq!(limited.json()["error"]["code"], "provider_limited");
    assert_eq!(limited.headers.get("retry-after").unwrap(), "17");
    // A Retry-After that is not a number is the provider's words: not passed on.
    *r.fake.retry_after.lock().await = Some("Wed, 21 Oct 2026 07:28:00 GMT".to_owned());
    let dated = ask("e429").await;
    assert!(dated.headers.get("retry-after").is_none());

    for id in ["e500", "e302"] {
        let reply = ask(id).await;
        assert_eq!(reply.status, 502, "{id}: {}", reply.text);
        assert_eq!(reply.json()["error"]["code"], "provider_unavailable");
        clean(id, &reply.text);
    }
    let refused = ask("e401").await;
    assert_eq!(refused.status, 403);
    assert_eq!(refused.json()["error"]["code"], "own_key_refused");
    clean("401", &refused.text);
    // The state is refused, the status route says so, and no call is made until a new key passes its check.
    assert_eq!(
        r.dir
            .get(ALICE, OwnProvider::Openai)
            .await
            .unwrap()
            .unwrap()
            .state,
        KeyState::Refused
    );
    let status = r.keys.status(ALICE).await.unwrap();
    assert_eq!(status[0].state, "refused");
    let hits = r.fake.hits();
    let after = ask("ok").await;
    assert_eq!(after.status, 404, "a refused key is not served");
    assert_eq!(r.fake.hits(), hits);

    // A provider that does not answer in time.
    let slow = rig_with(Duration::from_millis(300), Options::default(), true).await;
    let reply = slow
        .responses(&name(OwnProvider::Openai, "slow"), false)
        .await;
    assert_eq!(reply.status, 502);
    assert_eq!(reply.json()["error"]["code"], "provider_unavailable");

    // A redirect is not followed.
    let elsewhere = Fake::start().await;
    *r.fake.location.lock().await = format!("{}/v1/responses", elsewhere.base);
    r.dir
        .set_state(ALICE, OwnProvider::Openai, 1, KeyState::Ready)
        .await
        .unwrap();
    let redirected = ask("e302").await;
    assert_eq!(redirected.status, 502);
    assert_eq!(elsewhere.hits(), 0, "a redirect was followed, with the key");

    // The vault and the store that do not answer: 503, never a 404 and never a platform model.
    r.dir
        .set_state(ALICE, OwnProvider::Openai, 1, KeyState::Ready)
        .await
        .unwrap();
    r.keys.cache().forget(ALICE, OwnProvider::Openai).await;
    r.vault.set_down(true);
    let before = r.fake.hits();
    let cold = ask("ok").await;
    assert_eq!(
        (cold.status, cold.json()["error"]["code"].clone()),
        (503, json!("own_key_unavailable"))
    );
    assert_eq!(cold.headers.get("retry-after").unwrap(), "5");
    r.vault.set_down(false);
    r.dir.set_down(true);
    let down = ask("ok").await;
    assert_eq!(
        (down.status, down.json()["error"]["code"].clone()),
        (503, json!("own_key_unavailable"))
    );
    r.dir.set_down(false);
    assert_eq!(
        r.fake.hits(),
        before,
        "no provider was asked while the vault or the store was down"
    );

    // Through all of it, the platform's own provider was never asked and nothing was debited.
    assert_eq!(r.harness.stub.seen.lock().await.len(), platform_before);
    assert_eq!(r.debited().await, 0);
}

/// A warm cache serves while the vault is down (a key lives 60 s); a cold one is a 503.
#[tokio::test]
async fn a_warm_cache_serves_while_the_vault_is_down() {
    let r = rig().await;
    let model = name(OwnProvider::Openai, "ok");
    assert_eq!(r.responses(&model, false).await.status, 200);
    r.vault.set_down(true);
    assert_eq!(r.responses(&model, false).await.status, 200);
    assert_eq!(r.vault.reads(), 1);
}

/// SECURITY. The daily cap: at or over it, refused before the key is read and before the provider is asked, with its fixed
/// sentence, the provider and the time it resets; it resets at 00:00 UTC; an unreadable counter refuses the call.
#[tokio::test]
async fn the_daily_cap_refuses_before_the_provider_and_resets_at_midnight_utc() {
    let r = rig().await;
    let model = name(OwnProvider::Openai, "ok");
    r.dir
        .set_cap(ALICE, OwnProvider::Openai, Some(200))
        .await
        .unwrap();
    // 0 < 200: served (150). 150 < 200: served, and the run is over the cap by that call (300).
    assert_eq!(r.responses(&model, false).await.status, 200);
    assert_eq!(r.responses(&model, false).await.status, 200);
    assert_eq!(r.day_tokens(OwnProvider::Openai).await, 300);
    let (hits, reads) = (r.fake.hits(), r.vault.reads());
    let refused = r.responses(&model, false).await;
    assert_eq!(refused.status, 429, "{}", refused.text);
    let body = refused.json();
    assert_eq!(body["error"]["code"], "own_key_cap_reached");
    assert_eq!(body["error"]["provider"], "openai");
    assert_eq!(body["error"]["resetsAt"], "2026-12-23T00:00:00Z");
    assert_eq!(
        body["error"]["message"],
        "Your daily cap on your OpenAI key is reached. It resets at 00:00 UTC."
    );
    assert_eq!(refused.headers.get("retry-after").unwrap(), "50400");
    assert_eq!(
        (r.fake.hits(), r.vault.reads()),
        (hits, reads),
        "the provider and the vault were not asked"
    );
    // The same on the Messages door, in Anthropic's shape.
    let messages = r
        .call_at(MESSAGES, ALICE, ALICE, &json!({"model": model, "max_tokens": 8, "messages": [{"role": "user", "content": "hi"}]}))
        .await;
    assert_eq!(messages.status, 429);
    assert_eq!(
        messages.json()["error"]["details"]["error_code"],
        "own_key_cap_reached"
    );
    assert_eq!(
        messages.json()["error"]["details"]["resetsAt"],
        "2026-12-23T00:00:00Z"
    );
    // Exactly at the cap is refused too.
    r.dir
        .set_cap(ALICE, OwnProvider::Openai, Some(300))
        .await
        .unwrap();
    assert_eq!(r.responses(&model, false).await.status, 429);
    r.dir
        .set_cap(ALICE, OwnProvider::Openai, Some(301))
        .await
        .unwrap();
    assert_eq!(r.responses(&model, false).await.status, 200);
    // 00:00:00 UTC of the next day: a new counter.
    r.dir
        .set_cap(ALICE, OwnProvider::Openai, Some(200))
        .await
        .unwrap();
    assert_eq!(r.responses(&model, false).await.status, 429);
    r.clock
        .store(unix("2026-12-22T23:59:59Z"), Ordering::SeqCst);
    assert_eq!(r.responses(&model, false).await.status, 429);
    r.clock
        .store(unix("2026-12-23T00:00:00Z"), Ordering::SeqCst);
    assert_eq!(r.responses(&model, false).await.status, 200);
    // Another key of the same person has its own counter; no cap is no cap.
    r.dir
        .set_cap(ALICE, OwnProvider::Openai, None)
        .await
        .unwrap();
    assert_eq!(r.responses(&model, false).await.status, 200);
}

/// SECURITY. A cap or a counter that cannot be read is never "no cap": the call is a 503 and the provider is not asked.
#[tokio::test]
async fn a_counter_that_cannot_be_read_refuses_the_call() {
    let r = rig().await;
    let model = name(OwnProvider::Openai, "ok");
    r.dir
        .set_cap(ALICE, OwnProvider::Openai, Some(1_000_000))
        .await
        .unwrap();
    r.meter.day_down.store(true, Ordering::SeqCst);
    let reply = r.responses(&model, false).await;
    assert_eq!(
        (reply.status, reply.json()["error"]["code"].clone()),
        (503, json!("own_key_unavailable"))
    );
    assert_eq!(r.fake.hits(), 0);
    r.meter.day_down.store(false, Ordering::SeqCst);
    assert_eq!(r.responses(&model, false).await.status, 200);
}

/// SECURITY. Counting: what the provider reported; with none, the estimate; for a cut call, the partial count so far. The
/// served meter takes the same figure. No count, no usage event.
#[tokio::test]
async fn a_call_is_counted_by_the_providers_report_else_the_partial_else_the_estimate() {
    let r = rig().await;
    // No usage in the answer: the estimate, the request's text in bytes over 4, rounded up. The model name and the input.
    let name_of = name(OwnProvider::Openai, "nocount");
    let reply = r.responses(&name_of, false).await;
    assert_eq!(reply.status, 200);
    // A completed answer without a count: the booking and its text ("the answer": 3 tokens).
    let estimate = "hello there".len().div_ceil(4) as u64 + 3;
    assert_eq!(
        r.wait_day_tokens(OwnProvider::Openai, estimate).await,
        estimate
    );
    assert!(
        r.dir.served(ALICE, "2026-12").await.unwrap().is_empty(),
        "served holds only what the provider counted"
    );
    assert!(r.log.events().await.is_empty(), "no count, no event");

    // A stream cut before any count: the estimate and the text streamed ("the answer": 3 tokens).
    let before = r.day_tokens(OwnProvider::Openai).await;
    let cut = name(OwnProvider::Openai, "cut");
    let _ = r.responses(&cut, true).await;
    let estimate = "hello there".len().div_ceil(4) as u64 + 3;
    assert_eq!(
        r.wait_day_tokens(OwnProvider::Openai, before + estimate)
            .await,
        before + estimate
    );

    // Anthropic: the provider reported its input before the stream broke. That partial count, and an event with it.
    r.vault.put(VID, OwnProvider::Anthropic, 1, KEY).await;
    r.dir
        .put(
            ALICE,
            OwnProvider::Anthropic,
            &entry(OwnProvider::Anthropic, &["cut", "gate", "ok"], 1, None),
        )
        .await
        .unwrap();
    let partial = r
        .responses(&name(OwnProvider::Anthropic, "cut"), true)
        .await;
    let _ = partial;
    // The provider's opening count is its input (100): that, and the 10 bytes of text streamed before the break.
    assert_eq!(r.wait_day_tokens(OwnProvider::Anthropic, 103).await, 103);
    let events = r.usage(1).await;
    assert_eq!(events[0].total_tokens, 101);
    assert_eq!(events[0].billing, Billing::NoCharge);

    // The caller leaves in the middle of a stream: the partial count so far.
    let leaving = name(OwnProvider::Anthropic, "gate");
    let response = r
        .harness
        .client
        .post(format!("{}{RESPONSES}", r.harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", ALICE)
        .header("x-edge-sub", ALICE)
        .json(&json!({"model": leaving, "input": "hello there", "stream": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    drop(response);
    assert_eq!(r.wait_day_tokens(OwnProvider::Anthropic, 206).await, 206);
    r.fake.open();
    assert_eq!(r.debited().await, 0);
}

/// SECURITY. Two calls racing for the last tokens under the cap: both began under it, so both finish (the run may pass the cap by
/// the calls in flight); each is counted once and exactly; the next call is refused.
#[tokio::test]
async fn two_calls_racing_for_the_last_tokens_are_both_counted_and_the_next_is_refused() {
    let r = rig().await;
    let model = name(OwnProvider::Openai, "gate");
    r.dir
        .set_cap(ALICE, OwnProvider::Openai, Some(160))
        .await
        .unwrap();
    let call = || async { r.responses(&model, true).await };
    let both = async {
        let a = call();
        let b = call();
        let opening = async {
            for _ in 0..500 {
                if r.fake.hits() == 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            r.fake.open();
        };
        let (a, b, ()) = tokio::join!(a, b, opening);
        (a, b)
    };
    let (a, b) = both.await;
    assert_eq!((a.status, b.status), (200, 200), "{} {}", a.text, b.text);
    assert_eq!(
        r.wait_day_tokens(OwnProvider::Openai, 300).await,
        300,
        "each call counted once"
    );
    assert_eq!(r.dir.served(ALICE, "2026-12").await.unwrap()[&model], 300);
    assert_eq!(r.responses(&model, true).await.status, 429);
    assert_eq!(r.debited().await, 0);
}

/// SECURITY. A `forget` during a call: the call may finish, nothing it used is written back, the key is gone from the cache
/// and the next call is an unknown name at once.
#[tokio::test]
async fn a_forget_during_a_call_lets_it_finish_and_it_still_counts() {
    let r = rig().await;
    let model = name(OwnProvider::Openai, "gate");
    let calling = async { r.responses(&model, true).await };
    let forgetting = async {
        for _ in 0..500 {
            if r.fake.hits() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        r.keys.forget(ALICE, "openai").await.unwrap();
        assert!(r.keys.cache().is_empty().await);
        r.fake.open();
    };
    let (reply, ()) = tokio::join!(calling, forgetting);
    assert_eq!(
        reply.status, 200,
        "the call in flight finished: {}",
        reply.text
    );
    assert!(reply.text.contains("the answer"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        r.dir
            .get(ALICE, OwnProvider::Openai)
            .await
            .unwrap()
            .is_none()
    );
    // The day's counter and the month's meter are the provider's, not the entry's: a forget keeps them, so the call that ends after it
    // still counts (the rule before the follow-up deleted the counter with the entry; only forget-all does now).
    assert_eq!(
        r.day_tokens(OwnProvider::Openai).await,
        150,
        "the call that ended after the forget counted"
    );
    assert_eq!(r.dir.served(ALICE, "2026-12").await.unwrap()[&model], 150);
    assert!(
        r.keys.cache().is_empty().await,
        "the key did not come back to the cache"
    );
    let hits = r.fake.hits();
    let next = r.responses(&model, true).await;
    assert_eq!(next.status, 404);
    assert_eq!(r.fake.hits(), hits);
}

/// SECURITY. A key version that changes during a call: the call in flight ends on the key it began with; the next call uses the
/// new one; a 401 to the old version never refuses the new one.
#[tokio::test]
async fn a_new_key_version_during_a_call_serves_the_next_call_and_a_401_to_the_old_one_refuses_nothing_new()
 {
    let r = rig().await;
    let model = name(OwnProvider::Openai, "ok");
    let late = name(OwnProvider::Openai, "g401");
    let calling = async { r.responses(&late, false).await };
    let replacing = async {
        for _ in 0..500 {
            if r.fake.hits() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // What a passed check does: the new version serves, the cache is dropped.
        r.vault.put(VID, OwnProvider::Openai, 2, KEY2).await;
        let mut next = r
            .dir
            .get(ALICE, OwnProvider::Openai)
            .await
            .unwrap()
            .unwrap();
        next.version = 2;
        let (_, stamp) = r.dir.get_stamped(ALICE, OwnProvider::Openai).await.unwrap();
        assert!(
            r.dir
                .put_checked(ALICE, OwnProvider::Openai, &stamp, &next)
                .await
                .unwrap()
        );
        r.keys.cache().forget(ALICE, OwnProvider::Openai).await;
        r.fake.open();
    };
    let (old, ()) = tokio::join!(calling, replacing);
    assert_eq!(old.status, 403);
    assert_eq!(old.json()["error"]["code"], "own_key_refused");
    let entry = r
        .dir
        .get(ALICE, OwnProvider::Openai)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (entry.version, entry.state),
        (2, KeyState::Ready),
        "the new version is not refused"
    );
    let next = r.responses(&model, false).await;
    assert_eq!(next.status, 200, "{}", next.text);
    let seen = r.fake.seen.lock().await.clone();
    assert_eq!(
        seen[0].authorization.as_deref(),
        Some(&*format!("Bearer {KEY}"))
    );
    assert_eq!(
        seen[1].authorization.as_deref(),
        Some(&*format!("Bearer {KEY2}"))
    );
}

/// The rate limit and the calls in flight come before any work of the directory or the vault.
#[tokio::test]
async fn the_rate_limit_comes_before_the_directory_and_the_vault() {
    use adam_request_verify::testkit::{FixedClock, MemoryStore};
    let options = Options {
        limits: Some(common::LimitsSetup {
            window_secs: 60,
            default: Some(adam_gateway::config::ModelLimitSection {
                per_account: Some(1),
                total: None,
            }),
            models: std::collections::BTreeMap::new(),
            store: MemoryStore::new(),
            clock: FixedClock::at(1_900_000_050),
        }),
        ..Options::default()
    };
    let r = rig_with(Duration::from_secs(60), options, true).await;
    r.dir.set_down(true);
    let model = name(OwnProvider::Openai, "ok");
    // The first call is counted, and then the directory does not answer: 503.
    assert_eq!(r.responses(&model, false).await.status, 503);
    // The second is over the limit: 429, and it never reached the directory.
    let limited = r.responses(&model, false).await;
    assert_eq!(limited.status, 429, "{}", limited.text);
    assert_eq!(limited.json()["error"]["code"], "rate_limit_exceeded");
    assert_eq!(r.vault.reads(), 0);
}

/// SECURITY. Whatever the call does, the key is in nothing the caller sees: every answer of every failure above, and the
/// `Debug` of what holds it. (The logs, spans and metrics are scanned in `own_keys_planted_calls.rs`.)
#[tokio::test]
async fn the_key_is_in_no_answer_and_no_debug_output() {
    let r = rig().await;
    let mut texts = Vec::new();
    for id in ["ok", "e401", "e429", "e500", "e402", "nocount", "cut"] {
        r.dir
            .set_state(ALICE, OwnProvider::Openai, 1, KeyState::Ready)
            .await
            .unwrap();
        for stream in [false, true] {
            let reply = r.responses(&name(OwnProvider::Openai, id), stream).await;
            texts.push(format!(
                "{} {:?} {}",
                reply.status, reply.headers, reply.text
            ));
        }
    }
    for text in &texts {
        assert!(!text.contains("PLANTED"), "{text}");
    }
    let events = r.log.events().await;
    assert!(!format!("{events:?}").contains("PLANTED"));
    assert!(!r.dir.dump(ALICE).await.contains("PLANTED"));
    assert!(!format!("{:?}", r.keys).contains("PLANTED"));
    let _: Value = json!(null);
}

/// A rig whose gateway keeps responses, so that `background` reaches the refusal of the own model and not the refusal of a
/// missing store.
async fn with_store() -> Rig {
    rig_with(
        Duration::from_secs(60),
        Options {
            responses: Some(std::sync::Arc::new(
                adam_gateway::store::MemoryResponseStore::new(
                    adam_gateway::store::DEFAULT_RETENTION,
                ),
            )),
            ..Options::default()
        },
        true,
    )
    .await
}

const GOLDEN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/own_keys");

/// Run the golden file `name` as a call as the owner and compare the status, the headers it lists and the whole body.
async fn against_golden(r: &Rig, name: &str, account: &str, sub: &str) {
    let text = std::fs::read_to_string(format!("{GOLDEN}/{name}.json")).expect("a golden file");
    let golden: Value = serde_json::from_str(&text).unwrap();
    let request = &golden["request"];
    assert_eq!(request["method"], "POST");
    let reply = r
        .call_at(
            request["path"].as_str().unwrap(),
            account,
            sub,
            &request["body"],
        )
        .await;
    let response = &golden["response"];
    assert_eq!(
        i64::from(reply.status),
        response["status"].as_i64().unwrap(),
        "{name}: {}",
        reply.text
    );
    for (header, value) in response["headers"].as_object().unwrap() {
        assert_eq!(
            reply
                .headers
                .get(header.as_str())
                .and_then(|v| v.to_str().ok()),
            value.as_str(),
            "{name}: {header}"
        );
    }
    if response["headers"].get("retry-after").is_none() {
        assert!(reply.headers.get("retry-after").is_none(), "{name}");
    }
    assert_eq!(reply.json(), response["body"], "{name}");
    clean(name, &reply.text);
}

/// The orchestrator's agent parses these files, so the gateway's answers are held to them.
#[tokio::test]
async fn the_call_errors_are_the_golden_files() {
    let r = with_store().await;
    *r.fake.retry_after.lock().await = Some("17".to_owned());
    against_golden(&r, "call-404-model_not_found", ALICE, "bob").await;
    against_golden(&r, "call-400-own_model_unsupported", ALICE, ALICE).await;
    against_golden(&r, "call-429-provider_limited", ALICE, ALICE).await;
    against_golden(&r, "call-502-provider_unavailable", ALICE, ALICE).await;
    against_golden(&r, "call-400-provider_rejected_request", ALICE, ALICE).await;
    against_golden(&r, "call-403-own_key_refused", ALICE, ALICE).await;
    // The refused key is served again after a check passes.
    r.dir
        .set_state(ALICE, OwnProvider::Openai, 1, KeyState::Ready)
        .await
        .unwrap();
    r.dir
        .set_cap(ALICE, OwnProvider::Openai, Some(100))
        .await
        .unwrap();
    assert_eq!(
        r.responses(&name(OwnProvider::Openai, "ok"), false)
            .await
            .status,
        200
    );
    against_golden(&r, "call-429-own_key_cap_reached", ALICE, ALICE).await;
    r.dir.set_down(true);
    against_golden(&r, "call-503-own_key_unavailable", ALICE, ALICE).await;
}

/// SECURITY. With the store down, every call on a name that looks like an own model is a 503 `own_key_unavailable`, on every door,
/// for the owner, for another person and for a name nobody holds: never a 404, never a platform model, and no provider is asked.
#[tokio::test]
async fn with_the_store_down_every_own_call_is_a_503_on_every_door() {
    let r = rig().await;
    r.dir.set_down(true);
    let platform = r.harness.stub.seen.lock().await.len();
    for door in [RESPONSES, CHAT, MESSAGES] {
        for (account, model) in [
            (ALICE, name(OwnProvider::Openai, "ok")),
            ("bob", name(OwnProvider::Openai, "ok")),
            (ALICE, name(OwnProvider::Openai, "nothing")),
        ] {
            let body = match door {
                CHAT => json!({"model": model, "messages": [{"role": "user", "content": "hi"}]}),
                MESSAGES => {
                    json!({"model": model, "max_tokens": 8, "messages": [{"role": "user", "content": "hi"}]})
                }
                _ => json!({"model": model, "input": "hi"}),
            };
            let reply = r.call_at(door, account, account, &body).await;
            assert_eq!(reply.status, 503, "{door} {account}: {}", reply.text);
            assert!(reply.text.contains("own_key_unavailable"), "{}", reply.text);
        }
    }
    assert_eq!(r.fake.hits(), 0);
    assert_eq!(r.vault.reads(), 0);
    assert_eq!(r.harness.stub.seen.lock().await.len(), platform);
}

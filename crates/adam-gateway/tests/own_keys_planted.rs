//! The key is in no log, trace, metric, error text, `Debug` output or answer: a planted key through success, a wrong key,
//! a provider error that echoes it, a timeout, a vault failure and a redirect. Its own test binary: it installs the global
//! subscriber of `adam_service::testing`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "own_common.rs"]
mod own_common;

use std::collections::HashMap;
use std::time::Duration;

use adam_gateway::own_keys::OwnProvider;
use adam_gateway::own_keys::checker::{CheckFailure, Checker};
use adam_gateway::own_keys::directory::OwnKeyDirectory;
use adam_service::testing::capture_telemetry;
use own_common::*;
use serde_json::json;

const PLANTED: &str = "sk-PLANTED-0123456789-SECRET";

/// A provider error that echoes the key, as providers do.
fn echoing(status: u16) -> Script {
    Script::status(
        status,
        &format!(
            r#"{{"error":{{"message":"Incorrect API key provided: {PLANTED}. insufficient_quota","code":"x"}}}}"#
        ),
    )
}

fn assert_clean(what: &str, text: &str) {
    assert!(!text.contains(PLANTED), "{what} holds the key: {text}");
    assert!(
        !text.contains("PLANTED"),
        "{what} holds part of the key: {text}"
    );
}

#[tokio::test]
async fn the_key_is_in_nothing_a_caller_a_log_or_a_span_can_see() {
    let telemetry = capture_telemetry().await;
    let w = world_with(Duration::from_millis(400), Duration::from_secs(60)).await;
    w.vault.put(VID, OwnProvider::Openai, 1, PLANTED).await;
    w.vault.put(VID, OwnProvider::Anthropic, 1, PLANTED).await;
    let second = ProviderStub::start(Script::ok(json!([{"id": "x"}]))).await;
    let mut seen = Vec::new();
    let check = |provider: &str| {
        let path = format!("/internal/own-keys/p-1/{provider}");
        let router = w.router.clone();
        async move {
            call(
                &router,
                "PUT",
                &path,
                Some(&json!({"vaultId": VID, "version": 1})),
                None,
            )
            .await
        }
    };

    // Success, a wrong key (the provider echoes it), a quota (echo), a provider error (echo), a timeout.
    w.stub.say(Script::ok(json!([{"id": "gpt-4.1"}]))).await;
    seen.push(("success", check("openai").await));
    w.stub.say(echoing(401)).await;
    seen.push(("wrong key", check("openai").await));
    w.stub.say(echoing(429)).await;
    seen.push(("quota", check("openai").await));
    w.stub.say(echoing(500)).await;
    seen.push(("provider error", check("openai").await));
    let mut slow = Script::ok(json!([]));
    slow.delay = Duration::from_secs(3);
    w.stub.say(slow).await;
    seen.push(("timeout", check("openai").await));
    // A redirect to a host the list did not name.
    let mut redirect = Script::status(302, "");
    redirect.location = Some(format!("{}/v1/models", second.base));
    w.stub.say(redirect).await;
    seen.push(("redirect", check("openai").await));
    // A vault that does not answer.
    w.vault.set_down(true);
    seen.push(("vault down", check("anthropic").await));
    w.vault.set_down(false);

    let classes: Vec<_> = seen
        .iter()
        .map(|(what, answer)| (*what, answer.status))
        .collect();
    assert_eq!(
        classes,
        [
            ("success", 200),
            ("wrong key", 422),
            ("quota", 422),
            ("provider error", 422),
            ("timeout", 422),
            ("redirect", 422),
            ("vault down", 503)
        ]
    );
    for (what, answer) in &seen {
        assert_clean(what, &String::from_utf8_lossy(&answer.raw));
        assert_clean(what, &format!("{:?}", answer.headers));
    }
    // The redirect was not followed: the other host never saw a request, and so never the key.
    assert_eq!(second.hits(), 0, "a redirect was followed");
    // Nothing the process can print holds it.
    assert_clean("OwnKeys Debug", &format!("{:?}", w.keys));
    assert_clean("directory", &w.dir.dump("p-1").await);
    let entry = w.dir.get("p-1", OwnProvider::Openai).await.unwrap();
    assert_clean("entry", &format!("{entry:?}"));
    assert_clean("entry JSON", &serde_json::to_string(&entry).unwrap());
    // The key held by a call in flight still never prints.
    w.dir
        .put("p-2", OwnProvider::Openai, &entry.clone().unwrap())
        .await
        .unwrap();
    let held = w
        .keys
        .key_for("p-1", OwnProvider::Openai, &entry.unwrap())
        .await
        .unwrap();
    assert_clean("OwnKey Debug", &format!("{held:?} {:?}", Some(&held)));

    tokio::time::sleep(Duration::from_millis(100)).await;
    telemetry.assert_never_recorded(&[PLANTED, "PLANTED"]).await;
    telemetry.assert_fields_allowed().await;
}

#[tokio::test]
async fn each_failure_class_is_told_as_a_class_and_nothing_else() {
    let w = world_with(Duration::from_millis(300), Duration::from_secs(60)).await;
    w.vault.put(VID, OwnProvider::Openai, 1, PLANTED).await;
    let checker = Checker::for_stub_servers_only(
        HashMap::from([(OwnProvider::Openai, w.stub.base.clone())]),
        Duration::from_millis(300),
    )
    .unwrap();
    let key = adam_gateway::own_keys::secret::OwnKey::new(PLANTED.to_owned());
    for (script, class) in [
        (echoing(401), CheckFailure::Auth),
        (echoing(403), CheckFailure::Auth),
        (echoing(402), CheckFailure::Quota),
        (echoing(429), CheckFailure::Quota),
        (echoing(500), CheckFailure::Unreachable),
        (echoing(404), CheckFailure::Unreachable),
        (Script::status(200, "not json"), CheckFailure::Unreachable),
    ] {
        w.stub.say(script).await;
        let failure = checker.list(OwnProvider::Openai, &key).await.err().unwrap();
        assert_eq!(failure, class);
        assert_clean("failure", &format!("{failure:?} {}", failure.class()));
    }
}

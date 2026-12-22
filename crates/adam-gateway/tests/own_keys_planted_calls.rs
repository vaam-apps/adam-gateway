//! SECURITY. The key is in no log, trace, metric, error text, `Debug` output, usage record or answer of a call: a planted key through
//! a success, a streamed answer, a provider error that echoes it, a refused key, a limited key, a timeout, a redirect, a vault that
//! is down and a cap. Its own test binary: it installs the global subscriber of `adam_service::testing`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;
#[path = "support/own_calls.rs"]
mod own_calls_common;

use std::time::Duration;

use adam_gateway::own_keys::OwnProvider;
use adam_gateway::own_keys::directory::{KeyState, OwnKeyDirectory};
use adam_service::testing::capture_telemetry;
use common::Options;
use own_calls_common::*;

#[tokio::test]
async fn the_key_is_in_nothing_a_call_writes_or_shows() {
    let telemetry = capture_telemetry().await;
    let r = rig_with(Duration::from_millis(400), Options::default(), true).await;
    let elsewhere = Fake::start().await;
    *r.fake.location.lock().await = format!("{}/v1/responses", elsewhere.base);
    let mut seen = Vec::new();
    for id in [
        "ok", "e401", "e429", "e500", "e402", "e302", "e403", "e400", "slow", "nocount", "cut",
        "ejson200", "efailed", "eerror",
    ] {
        r.dir
            .set_state(ALICE, OwnProvider::Openai, 1, KeyState::Ready)
            .await
            .unwrap();
        for stream in [false, true] {
            let reply = r.responses(&name(OwnProvider::Openai, id), stream).await;
            seen.push(format!(
                "{id} {} {:?} {}",
                reply.status, reply.headers, reply.text
            ));
        }
    }
    // A vault that does not answer, with a cold cache; and a cap.
    r.dir
        .set_state(ALICE, OwnProvider::Openai, 1, KeyState::Ready)
        .await
        .unwrap();
    r.keys.cache().forget(ALICE, OwnProvider::Openai).await;
    r.vault.set_down(true);
    let reply = r.responses(&name(OwnProvider::Openai, "ok"), false).await;
    seen.push(format!("vault down {} {}", reply.status, reply.text));
    r.vault.set_down(false);
    r.dir
        .set_cap(ALICE, OwnProvider::Openai, Some(1))
        .await
        .unwrap();
    let reply = r.responses(&name(OwnProvider::Openai, "ok"), false).await;
    seen.push(format!("cap {} {}", reply.status, reply.text));
    for text in &seen {
        assert!(!text.contains("PLANTED"), "{text}");
        assert!(!text.contains("Incorrect API key"), "{text}");
    }
    // The redirect was not followed: the other host never saw a request.
    assert_eq!(elsewhere.hits(), 0, "a redirect was followed with the key");
    // The key went to the provider's host, in its header, and nowhere else: not in a body, not in a path.
    for one in r.fake.seen.lock().await.iter() {
        assert!(!one.body.to_string().contains("PLANTED"));
        assert!(!one.path.contains("PLANTED"));
    }
    let events = format!("{:?}", r.log.events().await);
    assert!(!events.contains("PLANTED"), "a usage record holds the key");
    assert!(!r.dir.dump(ALICE).await.contains("PLANTED"));
    assert!(!format!("{:?}", r.keys).contains("PLANTED"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    telemetry
        .assert_never_recorded(&["PLANTED", KEY, KEY2])
        .await;
    telemetry.assert_fields_allowed().await;
}

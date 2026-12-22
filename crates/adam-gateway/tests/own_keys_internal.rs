//! The internal API of the own keys against its golden files: one per route and answer. The orchestrator copies the same
//! files, so a handler that answers differently fails here before it fails there.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "own_common.rs"]
mod own_common;

use adam_gateway::own_keys::OwnProvider;
use adam_gateway::own_keys::directory::{DirEntry, KeyState, OwnKeyDirectory};
use adam_gateway::own_keys::name::OwnModel;
use own_common::*;
use serde_json::{Value, json};

const GOLDEN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/own_keys");

fn golden(name: &str) -> Value {
    let text = std::fs::read_to_string(format!("{GOLDEN}/{name}.json")).expect("a golden file");
    serde_json::from_str(&text).expect("golden JSON")
}

fn entry(version: u64, state: KeyState, last: Option<i64>) -> DirEntry {
    DirEntry {
        vault_id: VID.to_owned(),
        version,
        models: vec![OwnModel {
            name: "own.openai.gpt-4.1".into(),
            id: "gpt-4.1".into(),
            label: "gpt-4.1".into(),
        }],
        state,
        cap: None,
        last_used_at: last,
    }
}

/// Run the golden file `name` against `world`, with `auth` as the caller, and compare everything it states.
async fn expect(world: &World, name: &str, auth: Option<&str>) {
    let golden = golden(name);
    let request = &golden["request"];
    let answer = call(
        &world.router,
        request["method"].as_str().unwrap(),
        request["path"].as_str().unwrap(),
        request.get("body"),
        auth,
    )
    .await;
    let response = &golden["response"];
    assert_eq!(
        u64::from(answer.status),
        response["status"].as_u64().unwrap(),
        "{name}: status; body {:?}",
        answer.body()
    );
    for (header, value) in response["headers"].as_object().unwrap() {
        assert_eq!(
            answer
                .headers
                .get(header.as_str())
                .and_then(|v| v.to_str().ok()),
            value.as_str(),
            "{name}: header {header}"
        );
    }
    match response.get("body") {
        Some(body) => assert_eq!(answer.body().as_ref(), Some(body), "{name}: body"),
        None => assert!(answer.raw.is_empty(), "{name}: no body"),
    }
}

#[tokio::test]
async fn check_200_serves_the_models_the_provider_lists() {
    let w = world().await;
    w.vault.put(VID, OwnProvider::Fireworks, 3, "k-fw").await;
    w.stub
        .say(Script::ok(json!([
            {"id": "gpt-oss-20b"},
            {"id": "accounts/fireworks/models/llama-v3p1-70b-instruct", "name": "Llama 3.1 70B Instruct"}
        ])))
        .await;
    expect(&w, "check-200", None).await;
    // On a pass it serves that version from then on.
    let held = w
        .dir
        .get("p-7f3a", OwnProvider::Fireworks)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((held.version, held.state), (3, KeyState::Ready));
    // The provider was asked on its list path with the person's key as a bearer, and nothing else.
    let seen = w.stub.seen.lock().await.clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/inference/v1/models");
    assert_eq!(seen[0].authorization.as_deref(), Some("Bearer k-fw"));
}

#[tokio::test]
async fn check_422_names_the_class_and_changes_nothing() {
    for (name, script) in [
        ("check-422-auth", Script::status(401, "{}")),
        (
            "check-422-quota",
            Script::status(429, r#"{"error":{"code":"insufficient_quota"}}"#),
        ),
        ("check-422-unreachable", Script::status(500, "boom")),
    ] {
        let w = world().await;
        w.vault.put(VID, OwnProvider::Openai, 1, "k").await;
        w.stub.say(script).await;
        expect(&w, name, None).await;
        assert!(
            w.dir
                .get("p-7f3a", OwnProvider::Openai)
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn check_refuses_an_older_version_and_serves_the_old_one() {
    let w = world().await;
    w.dir
        .put(
            "p-7f3a",
            OwnProvider::Openai,
            &entry(2, KeyState::Ready, None),
        )
        .await
        .unwrap();
    w.vault.put(VID, OwnProvider::Openai, 1, "k").await;
    expect(&w, "check-409-stale_version", None).await;
    assert_eq!(
        w.dir
            .get("p-7f3a", OwnProvider::Openai)
            .await
            .unwrap()
            .unwrap()
            .version,
        2
    );
    assert_eq!(w.stub.hits(), 0, "no provider call for a stale version");
}

#[tokio::test]
async fn check_503_when_the_vault_does_not_answer() {
    let w = world().await;
    w.vault.set_down(true);
    expect(&w, "check-503-vault_unavailable", None).await;
}

#[tokio::test]
async fn check_404_and_400() {
    let w = world().await;
    expect(&w, "check-404-unknown_provider", None).await;
    expect(&w, "check-400-bad_request", None).await;
}

#[tokio::test]
async fn forget_is_204_always_and_drops_everything() {
    let w = world().await;
    expect(&w, "forget-204", None).await; // nothing held
    for p in [OwnProvider::Openai, OwnProvider::Mistral] {
        w.dir
            .put("p-7f3a", p, &entry(1, KeyState::Ready, None))
            .await
            .unwrap();
    }
    w.dir
        .add_tokens(
            "p-7f3a",
            OwnProvider::Openai,
            "own.openai.gpt-4.1",
            "20261222",
            "2026-12",
            9,
        )
        .await
        .unwrap();
    expect(&w, "forget-204", None).await;
    assert!(
        w.dir
            .get("p-7f3a", OwnProvider::Openai)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        w.dir
            .get("p-7f3a", OwnProvider::Mistral)
            .await
            .unwrap()
            .is_some()
    );
    expect(&w, "forget-all-204", None).await;
    assert!(
        w.dir
            .get("p-7f3a", OwnProvider::Mistral)
            .await
            .unwrap()
            .is_none()
    );
    assert!(w.dir.served("p-7f3a", "2026-12").await.unwrap().is_empty());
}

#[tokio::test]
async fn cap_sets_clears_and_refuses() {
    let w = world().await;
    expect(&w, "cap-404-no_key", None).await;
    w.dir
        .put(
            "p-7f3a",
            OwnProvider::Openai,
            &entry(1, KeyState::Ready, None),
        )
        .await
        .unwrap();
    expect(&w, "cap-204", None).await;
    assert_eq!(
        w.dir
            .get("p-7f3a", OwnProvider::Openai)
            .await
            .unwrap()
            .unwrap()
            .cap,
        Some(200_000)
    );
    expect(&w, "cap-204-clear", None).await;
    assert_eq!(
        w.dir
            .get("p-7f3a", OwnProvider::Openai)
            .await
            .unwrap()
            .unwrap()
            .cap,
        None
    );
    expect(&w, "cap-400-bad_cap", None).await;
}

#[tokio::test]
async fn status_and_served_read_only_that_persons_entries() {
    let w = world().await;
    expect(&w, "status-200-empty", None).await;
    let last = chrono::DateTime::parse_from_rfc3339("2026-12-21T09:30:00Z")
        .unwrap()
        .timestamp();
    w.dir
        .put(
            "p-7f3a",
            OwnProvider::Anthropic,
            &entry(1, KeyState::Refused, Some(last)),
        )
        .await
        .unwrap();
    w.dir
        .put(
            "p-7f3a",
            OwnProvider::Openai,
            &entry(1, KeyState::Ready, None),
        )
        .await
        .unwrap();
    // Another person's key is never in this person's status.
    w.dir
        .put(
            "someone-else",
            OwnProvider::Mistral,
            &entry(1, KeyState::Ready, None),
        )
        .await
        .unwrap();
    expect(&w, "status-200", None).await;

    expect(&w, "served-200-empty", None).await;
    for (name, n) in [
        ("own.openai.gpt-4.1", 120_345),
        ("own.openai.gpt-4.1-mini", 900),
    ] {
        w.dir
            .add_tokens(
                "p-7f3a",
                OwnProvider::Openai,
                name,
                "20261201",
                "2026-12",
                n,
            )
            .await
            .unwrap();
    }
    w.dir
        .add_tokens(
            "someone-else",
            OwnProvider::Openai,
            "own.openai.other",
            "20261201",
            "2026-12",
            5,
        )
        .await
        .unwrap();
    expect(&w, "served-200", None).await;
    expect(&w, "served-400-bad_request", None).await;
}

#[tokio::test]
async fn only_the_orchestrators_signature_passes() {
    let w = world().await;
    expect(&w, "any-401-unauthenticated", Some("bad")).await;
    expect(&w, "any-403-forbidden", Some("other")).await;
    // Every route is behind it, not only the one the golden file names.
    for (method, path) in [
        ("PUT", "/internal/own-keys/p/openai"),
        ("DELETE", "/internal/own-keys/p/openai"),
        ("DELETE", "/internal/own-keys/p"),
        ("PUT", "/internal/own-keys/p/openai/cap"),
        ("GET", "/internal/own-keys/p"),
        ("GET", "/internal/own-keys/p/served?month=2026-12"),
    ] {
        for (auth, status) in [("bad", 401), ("other", 403)] {
            let answer = call(
                &w.router,
                method,
                path,
                Some(&json!({"dailyTokens": 1})),
                Some(auth),
            )
            .await;
            assert_eq!(answer.status, status, "{method} {path} as {auth}");
        }
    }
    assert_eq!(w.stub.hits(), 0);
}

#[tokio::test]
async fn a_store_that_does_not_answer_is_a_503_on_every_route_that_uses_it() {
    let w = world().await;
    w.dir.set_down(true);
    expect(&w, "any-503-store_unavailable", None).await;
    for (method, path, body) in [
        ("DELETE", "/internal/own-keys/p/openai", None),
        ("DELETE", "/internal/own-keys/p", None),
        (
            "PUT",
            "/internal/own-keys/p/openai/cap",
            Some(json!({"dailyTokens": 5})),
        ),
        ("GET", "/internal/own-keys/p/served?month=2026-12", None),
    ] {
        let answer = call(&w.router, method, path, body.as_ref(), None).await;
        assert_eq!(answer.status, 503, "{method} {path}");
        assert_eq!(answer.headers.get("retry-after").unwrap(), "5");
    }
    // The identity store down is a 503 too, never a pass.
    let answer = call(&w.router, "GET", "/internal/own-keys/p", None, Some("down")).await;
    assert_eq!(answer.status, 503);
}

#[tokio::test]
async fn a_json_signed_body_is_read_as_json() {
    use tower::ServiceExt as _;
    let w = world().await;
    w.dir
        .put("p", OwnProvider::Openai, &entry(1, KeyState::Ready, None))
        .await
        .unwrap();
    let request = axum::http::Request::builder()
        .method("PUT")
        .uri("/internal/own-keys/p/openai/cap")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(r#"{"dailyTokens": 7}"#))
        .unwrap();
    let response = w.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), 204);
    assert_eq!(
        w.dir
            .get("p", OwnProvider::Openai)
            .await
            .unwrap()
            .unwrap()
            .cap,
        Some(7)
    );
}

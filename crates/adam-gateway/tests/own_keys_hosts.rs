//! No request can make the gateway call a host outside the fixed list, a redirect is not followed, and `forget` drops the
//! cached key at once.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "own_common.rs"]
mod own_common;

use std::time::Duration;

use adam_gateway::own_keys::OwnProvider;
use adam_gateway::own_keys::checker::{CheckFailure, Checker};
use adam_gateway::own_keys::directory::{DirEntry, KeyState};
use adam_gateway::own_keys::secret::OwnKey;
use own_common::*;
use serde_json::json;

#[test]
fn a_deployments_checker_asks_the_fixed_https_host_of_each_provider_and_no_other() {
    let checker = Checker::fixed().unwrap();
    for provider in OwnProvider::ALL {
        let base = checker.base(provider).unwrap();
        assert_eq!(base, provider.host());
        assert!(base.starts_with("https://"), "{base}");
    }
    let hosts: std::collections::BTreeSet<_> = OwnProvider::ALL.iter().map(|p| p.host()).collect();
    assert_eq!(hosts.len(), 7, "seven providers, seven hosts");
}

#[tokio::test]
async fn a_name_that_is_not_a_provider_reaches_no_host() {
    let w = world().await;
    w.vault.put(VID, OwnProvider::Openai, 1, "k").await;
    for provider in [
        "https:%2F%2Fevil.example",
        "evil.example",
        "openai@evil.example",
        "openai%2F..%2Fx",
        "OpenAI",
        "openai%20",
        "own.openai",
        "..",
        "",
    ] {
        let path = format!("/internal/own-keys/p/{provider}");
        for method in ["PUT", "DELETE"] {
            let answer = call(
                &w.router,
                method,
                &path,
                Some(&json!({"vaultId": VID, "version": 1, "dailyTokens": null, "baseUrl": "https://evil.example", "host": "evil.example"})),
                None,
            )
            .await;
            assert!(
                matches!(answer.status, 404 | 405 | 400),
                "{method} {provider}: {}",
                answer.status
            );
        }
    }
    assert_eq!(w.stub.hits(), 0);
    assert_eq!(w.vault.reads(), 0);
    // A body that names a host is read for its two members and no more: the stub that stands for the provider is asked, and
    // only on the provider's own list path.
    w.stub.say(Script::ok(json!([{"id": "m"}]))).await;
    let answer = call(
        &w.router,
        "PUT",
        "/internal/own-keys/p/openai",
        Some(&json!({"vaultId": VID, "version": 1, "dailyTokens": null, "baseUrl": "https://evil.example"})),
        None,
    )
    .await;
    assert_eq!(answer.status, 200);
    let seen = w.stub.seen.lock().await.clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/models");
}

#[tokio::test]
async fn a_redirect_is_not_followed_and_the_key_goes_nowhere_else() {
    let w = world().await;
    let elsewhere = ProviderStub::start(Script::ok(json!([{"id": "x"}]))).await;
    let mut redirect = Script::status(307, "");
    redirect.location = Some(format!("{}/v1/models", elsewhere.base));
    w.stub.say(redirect).await;
    let checker = Checker::for_stub_servers_only(
        [(OwnProvider::Openai, w.stub.base.clone())].into(),
        Duration::from_secs(2),
    )
    .unwrap();
    let failure = checker
        .list(OwnProvider::Openai, &OwnKey::new("sk-REDIRECT".into()))
        .await
        .err();
    assert_eq!(failure, Some(CheckFailure::Unreachable));
    assert_eq!(w.stub.hits(), 1);
    assert_eq!(elsewhere.hits(), 0);
}

fn entry(version: u64) -> DirEntry {
    DirEntry {
        eid: String::new(),
        vault_id: VID.to_owned(),
        version,
        models: vec![],
        state: KeyState::Ready,
        cap: None,
        last_used_at: None,
    }
}

#[tokio::test]
async fn forget_drops_the_cached_key_at_once_and_the_next_call_asks_the_vault() {
    let w = world().await;
    w.vault.put(VID, OwnProvider::Openai, 1, "k1").await;
    let held = entry(1);
    for (person, provider) in [
        ("p", OwnProvider::Openai),
        ("p", OwnProvider::Mistral),
        ("q", OwnProvider::Openai),
    ] {
        w.dir.put(person, provider, &held).await.unwrap();
    }
    w.keys
        .key_for("p", OwnProvider::Openai, &held)
        .await
        .unwrap();
    w.keys
        .key_for("p", OwnProvider::Openai, &held)
        .await
        .unwrap();
    assert_eq!(w.vault.reads(), 1, "the second call used the cache");
    assert_eq!(w.keys.cache().len().await, 1);

    let answer = call(
        &w.router,
        "DELETE",
        "/internal/own-keys/p/openai",
        None,
        None,
    )
    .await;
    assert_eq!(answer.status, 204);
    assert_eq!(w.keys.cache().len().await, 0, "gone at once");
    // The entry went with it: a call after a forget finds no key.
    assert!(
        w.keys
            .key_for("p", OwnProvider::Openai, &held)
            .await
            .is_err()
    );
    w.dir.put("p", OwnProvider::Openai, &held).await.unwrap();
    w.keys
        .key_for("p", OwnProvider::Openai, &held)
        .await
        .unwrap();
    // 1 first read, 1 for the call that found the entry gone (its key is read, then not kept), 1 now.
    assert_eq!(w.vault.reads(), 3, "read again from the vault");

    // `forget all` drops every provider's key of that person and no other person's.
    w.vault.put(VID, OwnProvider::Mistral, 1, "k2").await;
    w.keys
        .key_for("p", OwnProvider::Mistral, &held)
        .await
        .unwrap();
    w.keys
        .key_for("q", OwnProvider::Openai, &held)
        .await
        .unwrap();
    let answer = call(&w.router, "DELETE", "/internal/own-keys/p", None, None).await;
    assert_eq!(answer.status, 204);
    assert_eq!(w.keys.cache().len().await, 1, "only q's key is left");
}

#[tokio::test]
async fn forget_drops_the_cache_even_when_the_store_does_not_answer() {
    let w = world().await;
    w.vault.put(VID, OwnProvider::Openai, 1, "k1").await;
    w.dir
        .put("p", OwnProvider::Openai, &entry(1))
        .await
        .unwrap();
    w.keys
        .key_for("p", OwnProvider::Openai, &entry(1))
        .await
        .unwrap();
    w.dir.set_down(true);
    let answer = call(
        &w.router,
        "DELETE",
        "/internal/own-keys/p/openai",
        None,
        None,
    )
    .await;
    assert_eq!(answer.status, 503, "the caller repeats it");
    assert_eq!(w.keys.cache().len().await, 0, "but the key is already gone");
}

#[tokio::test(start_paused = true)]
async fn a_key_is_never_held_past_a_minute_whatever_the_setting() {
    let w = world_with(Duration::from_secs(5), Duration::from_secs(3600)).await;
    w.vault.put(VID, OwnProvider::Openai, 1, "k1").await;
    let held = entry(1);
    w.dir.put("p", OwnProvider::Openai, &held).await.unwrap();
    w.keys
        .key_for("p", OwnProvider::Openai, &held)
        .await
        .unwrap();
    tokio::time::advance(Duration::from_secs(59)).await;
    w.keys
        .key_for("p", OwnProvider::Openai, &held)
        .await
        .unwrap();
    assert_eq!(w.vault.reads(), 1);
    tokio::time::advance(Duration::from_secs(2)).await;
    w.keys
        .key_for("p", OwnProvider::Openai, &held)
        .await
        .unwrap();
    assert_eq!(
        w.vault.reads(),
        2,
        "after a minute the vault is asked again"
    );
}

#[tokio::test]
async fn a_new_version_that_passes_replaces_the_cached_one() {
    let w = world().await;
    w.vault.put(VID, OwnProvider::Openai, 1, "k1").await;
    w.vault.put(VID, OwnProvider::Openai, 2, "k2").await;
    w.dir
        .put("p", OwnProvider::Openai, &entry(1))
        .await
        .unwrap();
    let first = w
        .keys
        .key_for("p", OwnProvider::Openai, &entry(1))
        .await
        .unwrap();
    assert_eq!(first.expose(), "k1");
    w.stub.say(Script::ok(json!([{"id": "m"}]))).await;
    let answer = call(
        &w.router,
        "PUT",
        "/internal/own-keys/p/openai",
        Some(&json!({"vaultId": VID, "version": 2, "dailyTokens": null})),
        None,
    )
    .await;
    assert_eq!(answer.status, 200);
    assert_eq!(w.keys.cache().len().await, 0, "the old version is dropped");
    let second = w
        .keys
        .key_for("p", OwnProvider::Openai, &entry(2))
        .await
        .unwrap();
    assert_eq!(second.expose(), "k2");
}

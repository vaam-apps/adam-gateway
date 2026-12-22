//! A call on a person's own key goes to the provider's host directly, whatever proxy the environment names: the key must not pass
//! through one. The test starts a listener that stands for a proxy, and runs a call in a child process whose environment names it
//! (the crate forbids unsafe code, so the environment is set for the child, not for this process).
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;
#[path = "support/own_calls.rs"]
mod own_calls_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use adam_gateway::own_keys::OwnProvider;
use own_calls_support::*;

const CHILD: &str = "OWN_KEYS_PROXY_CHILD";

/// The child: a call on an own model, with `HTTP_PROXY` naming the listener of the parent. It must be served.
#[tokio::test]
async fn child_call_on_an_own_key() {
    if std::env::var(CHILD).is_err() {
        return;
    }
    let r = rig().await;
    for provider in [
        OwnProvider::Openai,
        OwnProvider::Anthropic,
        OwnProvider::Mistral,
    ] {
        r.vault.put(VID, provider, 1, KEY).await;
        r.dir
            .put(ALICE, provider, &entry(provider, &["ok"], 1, None))
            .await
            .unwrap();
        // The test's own client does not use the proxy either: it reaches the gateway on the local port.
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let reply = client
            .post(format!("{}/openai/v1/responses", r.harness.base))
            .header("x-edge-verified", "1")
            .header("x-account-id", ALICE)
            .header("x-edge-sub", ALICE)
            .json(&serde_json::json!({"model": name(provider, "ok"), "input": "hello there"}))
            .send()
            .await
            .unwrap();
        let status = reply.status().as_u16();
        let text = reply.text().await.unwrap();
        assert_eq!(status, 200, "{}: {text}", provider.id());
    }
    assert_eq!(r.fake.hits(), 3);
}

#[tokio::test]
async fn a_call_on_an_own_key_does_not_use_a_proxy() {
    if std::env::var(CHILD).is_ok() {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            if let Ok((socket, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                drop(socket);
            }
        }
    });
    let exe = std::env::current_exe().unwrap();
    let proxy = format!("http://127.0.0.1:{port}");
    let output = tokio::process::Command::new(exe)
        .args([
            "child_call_on_an_own_key",
            "--exact",
            "--nocapture",
            "--test-threads",
            "1",
        ])
        .env(CHILD, "1")
        .env("HTTP_PROXY", &proxy)
        .env("http_proxy", &proxy)
        .env("HTTPS_PROXY", &proxy)
        .env("https_proxy", &proxy)
        .env("ALL_PROXY", &proxy)
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(seen.load(Ordering::SeqCst), 0, "a call went to the proxy");
}

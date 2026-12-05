//! The start path with a TLS Redis (`rediss://`): the process links two rustls providers, so without a default installed the
//! Redis client panics when it builds its TLS config (the crash of 4.8.0 and 4.9.0 on a gateway whose response store is a TLS
//! Redis). The test runs in a process of its own, so no other test installs a provider first.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use adam_request_verify::redis_store::RedisStore;

#[tokio::test(flavor = "multi_thread")]
async fn a_tls_redis_url_does_not_panic_once_the_provider_is_installed() {
    adam_gateway::crypto::install_default_provider();
    // A listener that takes the connection and drops it: the client reaches its TLS setup and then fails on its own terms.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let _ = listener.accept().await;
        }
    });
    let result = RedisStore::connect(
        &format!("rediss://127.0.0.1:{port}/"),
        "gwtest:",
        Duration::from_millis(500),
        None,
        false,
    )
    .await;
    assert!(
        result.is_err(),
        "no TLS server answered, so the connect fails; it must not panic"
    );
}

#[test]
fn installing_twice_is_fine() {
    adam_gateway::crypto::install_default_provider();
    adam_gateway::crypto::install_default_provider();
    let _ = rustls::ClientConfig::builder();
}

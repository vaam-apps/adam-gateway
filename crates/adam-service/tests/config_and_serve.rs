use std::{collections::HashMap, time::Duration};

use adam_service::{
    config::{ConfigError, listen_addr_from},
    serve::serve_listener,
    telemetry,
};
use axum::{Router, routing::get};

fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    move |name| map.get(name).cloned()
}

#[test]
fn telemetry_without_an_endpoint_exports_nothing_and_is_repeatable() {
    let first = telemetry::init_with("test", None, None);
    assert!(!first.exporting());
    let second = telemetry::init_with("test", Some("json"), Some("  "));
    assert!(!second.exporting());
}

#[tokio::test]
async fn serve_answers_then_drains_on_shutdown() {
    let app = Router::new().route("/ping", get(|| async { "pong" }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(serve_listener(app, listener, async {
        let _ = stopped.await;
    }));

    let body = reqwest_get(&format!("http://{addr}/ping")).await;
    assert_eq!(body, "pong");

    stop.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("the server stops once told to")
        .expect("the task does not panic");
    assert!(result.is_ok());
}

async fn reqwest_get(url: &str) -> String {
    // A bare TCP exchange: the crate under test has no HTTP client dependency besides reqwest 0.13
    // (used for the JWKS), and this keeps the test independent of its feature set.
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let rest = url.strip_prefix("http://").unwrap();
    let (host, path) = rest.split_once('/').unwrap();
    let mut stream = tokio::net::TcpStream::connect(host).await.unwrap();
    stream
        .write_all(
            format!("GET /{path} HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response.rsplit("\r\n\r\n").next().unwrap().to_owned()
}

/// `HOST`/`PORT` are the platform's, and win over whatever the service configured (ANR-1558,
/// ANR-1580). The lookup is injected, so these run in parallel and need no `std::env::set_var`.
#[test]
fn the_platform_address_wins_and_an_unset_one_leaves_the_configured_address_alone() {
    let configured: std::net::SocketAddr = "127.0.0.1:8100".parse().unwrap();

    assert_eq!(
        listen_addr_from(configured, lookup(&[])).unwrap(),
        configured,
        "nothing set: the service's own address stands"
    );
    assert_eq!(
        listen_addr_from(configured, lookup(&[("PORT", "4321")])).unwrap(),
        "127.0.0.1:4321".parse().unwrap(),
        "PORT moves the port and leaves the host"
    );
    assert_eq!(
        listen_addr_from(configured, lookup(&[("HOST", "10.0.0.7")])).unwrap(),
        "10.0.0.7:8100".parse().unwrap(),
        "HOST moves the host and leaves the port"
    );
    assert_eq!(
        listen_addr_from(
            configured,
            lookup(&[("HOST", "10.0.0.7"), ("PORT", "4321")])
        )
        .unwrap(),
        "10.0.0.7:4321".parse().unwrap(),
        "both, together"
    );
    assert_eq!(
        listen_addr_from(configured, lookup(&[("HOST", ""), ("PORT", "  ")])).unwrap(),
        configured,
        "an empty variable is unset, not an address"
    );
    assert_eq!(
        listen_addr_from(configured, lookup(&[("HOST", "[::]")])).unwrap(),
        "[::]:8100".parse().unwrap(),
        "an IPv6 address written with brackets"
    );
}

#[test]
fn a_platform_address_that_cannot_be_used_is_an_error_naming_the_variable() {
    let configured: std::net::SocketAddr = "127.0.0.1:8100".parse().unwrap();

    let port = listen_addr_from(configured, lookup(&[("PORT", "http")])).unwrap_err();
    assert_eq!(
        port,
        ConfigError::Invalid {
            name: "PORT".to_owned(),
            reason: "expected a whole number between 1 and 65535".to_owned()
        }
    );

    // A name is refused rather than resolved: resolving at startup is a DNS dependency in the
    // boot path, and a failed lookup would leave the service bound somewhere the platform did not
    // ask for.
    let host = listen_addr_from(configured, lookup(&[("HOST", "example.test")])).unwrap_err();
    assert!(matches!(host, ConfigError::Invalid { name, .. } if name == "HOST"));
}

//! The vault adapter reads one key by its id and version, and does nothing else: no list, no write, no other path. Its errors
//! hold nothing the request or the answer held.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use adam_gateway::own_keys::OwnProvider;
use adam_gateway::own_keys::vault::{
    BaoAuth, BuildError, OpenBaoReader, OpenBaoSettings, OwnKeyVault, VaultError,
};
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

const VID: &str = "0123456789abcdef0123456789abcdef";

type Log = Arc<Mutex<Vec<(String, String, Option<String>)>>>;

async fn bao(State(log): State<Log>, request: Request<Body>) -> Response {
    let method = request.method().to_string();
    let uri = request
        .uri()
        .path_and_query()
        .map(ToString::to_string)
        .unwrap_or_default();
    let token = request
        .headers()
        .get("x-vault-token")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    log.lock().await.push((method.clone(), uri.clone(), token));
    if method == "POST" && uri == "/v1/auth/kubernetes/login" {
        return (StatusCode::OK, r#"{"auth":{"client_token":"s.the-token"}}"#).into_response();
    }
    if method == "GET" && uri.ends_with("?version=3") {
        return (
            StatusCode::OK,
            r#"{"data":{"data":{"key":"sk-PLANTED-VAULT-KEY"},"metadata":{"version":3}}}"#,
        )
            .into_response();
    }
    if uri.ends_with("?version=9") {
        return (StatusCode::NOT_FOUND, r#"{"errors":[]}"#).into_response();
    }
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "sk-PLANTED-VAULT-KEY echoed by a broken vault",
    )
        .into_response()
}

async fn start() -> (OpenBaoReader, Log, tempfile::TempDir) {
    let log: Log = Arc::default();
    let app = Router::new().fallback(bao).with_state(log.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let token_file = dir.path().join("token");
    std::fs::write(&token_file, "the-service-account-jwt\n").unwrap();
    let reader = OpenBaoReader::new(OpenBaoSettings {
        address,
        mount: "secret".into(),
        path_prefix: "people".into(),
        auth: BaoAuth::Kubernetes {
            role: "gateway".into(),
            mount: "kubernetes".into(),
            token_file,
        },
        ca_pem: None,
        timeout: Duration::from_secs(5),
        allow_insecure: true,
    })
    .unwrap();
    (reader, log, dir)
}

#[tokio::test]
async fn it_reads_one_version_of_one_key_and_sends_nothing_else() {
    let (reader, log, _dir) = start().await;
    let key = reader.read(VID, OwnProvider::Openai, 3).await.unwrap();
    assert_eq!(key.expose(), "sk-PLANTED-VAULT-KEY");
    let log = log.lock().await.clone();
    // The login, then one GET of the data path of that person and provider, at that version.
    assert_eq!(log.len(), 2, "{log:?}");
    assert_eq!(
        (log[0].0.as_str(), log[0].1.as_str()),
        ("POST", "/v1/auth/kubernetes/login")
    );
    assert_eq!(log[1].0, "GET");
    assert_eq!(
        log[1].1,
        format!("/v1/secret/data/people/{VID}/model-keys/openai?version=3")
    );
    assert_eq!(log[1].2.as_deref(), Some("s.the-token"));
    for (method, uri, _) in &log {
        assert!(
            !matches!(method.as_str(), "PUT" | "DELETE" | "PATCH" | "LIST"),
            "{method} {uri}"
        );
        assert!(
            !uri.contains("list=true") && !uri.contains("/metadata/"),
            "{uri}"
        );
    }
}

#[tokio::test]
async fn the_token_is_kept_between_reads_and_a_missing_version_is_missing() {
    let (reader, log, _dir) = start().await;
    reader.read(VID, OwnProvider::Anthropic, 3).await.unwrap();
    reader.read(VID, OwnProvider::Mistral, 3).await.unwrap();
    assert_eq!(
        log.lock()
            .await
            .iter()
            .filter(|(m, _, _)| m == "POST")
            .count(),
        1,
        "one login"
    );
    assert!(matches!(
        reader.read(VID, OwnProvider::Openai, 9).await,
        Err(VaultError::Missing)
    ));
}

#[tokio::test]
async fn an_error_holds_nothing_the_vault_said() {
    let (reader, _log, _dir) = start().await;
    let error = reader
        .read(VID, OwnProvider::Openai, 5)
        .await
        .err()
        .unwrap();
    assert_eq!(error, VaultError::Unavailable);
    for text in [
        format!("{error}"),
        format!("{error:?}"),
        format!("{reader:?}"),
    ] {
        assert!(
            !text.contains("PLANTED") && !text.contains("127.0.0.1"),
            "{text}"
        );
    }
}

#[tokio::test]
async fn an_id_that_is_not_a_vault_id_or_a_zero_version_never_reaches_the_vault() {
    let (reader, log, _dir) = start().await;
    for id in [
        "",
        "../../x",
        "ABCDEF0123456789ABCDEF0123456789",
        "0123",
        &"a".repeat(33),
    ] {
        assert_eq!(
            reader.read(id, OwnProvider::Openai, 1).await.err(),
            Some(VaultError::Missing),
            "{id}"
        );
    }
    assert_eq!(
        reader.read(VID, OwnProvider::Openai, 0).await.err(),
        Some(VaultError::Missing)
    );
    assert!(log.lock().await.is_empty());
}

#[test]
fn a_plain_http_vault_and_a_bad_name_are_refused_at_build() {
    let settings = |address: &str, mount: &str, insecure: bool| OpenBaoSettings {
        address: address.into(),
        mount: mount.into(),
        path_prefix: "people".into(),
        auth: BaoAuth::Token("t".into()),
        ca_pem: None,
        timeout: Duration::from_secs(1),
        allow_insecure: insecure,
    };
    assert_eq!(
        OpenBaoReader::new(settings("http://bao:8200", "secret", false)).err(),
        Some(BuildError::Insecure)
    );
    assert_eq!(
        OpenBaoReader::new(settings("https://bao:8200", "../secret", false)).err(),
        Some(BuildError::Name)
    );
    assert_eq!(
        OpenBaoReader::new(settings("https://user:pw@bao:8200", "secret", false)).err(),
        Some(BuildError::Address)
    );
    assert!(OpenBaoReader::new(settings("https://bao:8200", "secret", false)).is_ok());
}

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
            r#"{{"error":{{"message":"Incorrect API key provided: {PLANTED}.","code":"insufficient_quota"}}}}"#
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
                Some(&json!({"vaultId": VID, "version": 1, "dailyTokens": null})),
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
        (
            Script::status(429, &format!("insufficient_quota {PLANTED}")),
            CheckFailure::Unreachable,
        ),
        (Script::status(200, "not json"), CheckFailure::Unreachable),
    ] {
        w.stub.say(script).await;
        let failure = checker.list(OwnProvider::Openai, &key).await.err().unwrap();
        assert_eq!(failure, class);
        assert_clean("failure", &format!("{failure:?} {}", failure.class()));
    }
}

/// The same, through the real vault adapter and the real Redis directory: the key crosses an HTTP vault, a provider that echoes it
/// and a store, and is in none of what is logged, answered or stored.
#[tokio::test]
async fn the_key_is_nowhere_through_the_real_vault_and_redis_adapters() {
    use adam_gateway::own_keys::OwnKeys;
    use adam_gateway::own_keys::checker::Checker;
    use adam_gateway::own_keys::directory::RedisDirectory;
    use adam_gateway::own_keys::vault::{BaoAuth, OpenBaoReader, OpenBaoSettings};
    use adam_gateway::redis_store::RedisStore;

    let telemetry = capture_telemetry().await;
    let url = std::env::var("ANOTHER_TEST_REDIS_URL")
        .unwrap_or_else(|_| "redis://127.0.0.1:6379/".into());
    let prefix = format!("gwtest-planted-{}:", std::process::id());
    let Ok(store) =
        RedisStore::connect(&url, &prefix, Duration::from_millis(500), None, false).await
    else {
        assert!(
            std::env::var("ANOTHER_TEST_REQUIRE_REDIS").is_err(),
            "no Redis at {url}"
        );
        eprintln!("skipped: no Redis at {url}");
        return;
    };
    let store = std::sync::Arc::new(store);

    // A vault over HTTP that holds the planted key, and answers a broken version with the key echoed.
    let vault = axum::Router::new().fallback(
        |request: axum::http::Request<axum::body::Body>| async move {
            let uri = request.uri().to_string();
            if request.method() == "POST" {
                return (
                    axum::http::StatusCode::OK,
                    r#"{"auth":{"client_token":"s.t"}}"#.to_owned(),
                );
            }
            if uri.ends_with("?version=1") {
                return (
                    axum::http::StatusCode::OK,
                    format!(r#"{{"data":{{"data":{{"key":"{PLANTED}"}}}}}}"#),
                );
            }
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("broken, and it says {PLANTED}"),
            )
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, vault).await.unwrap() });
    let dir_path = tempfile::tempdir().unwrap();
    let jwt = dir_path.path().join("jwt");
    std::fs::write(&jwt, "the-jwt").unwrap();
    let reader = OpenBaoReader::new(OpenBaoSettings {
        address,
        mount: "secret".into(),
        path_prefix: "people".into(),
        auth: BaoAuth::Kubernetes {
            role: "model-gateway".into(),
            mount: "kubernetes".into(),
            token_file: jwt,
        },
        ca_pem: None,
        timeout: Duration::from_secs(2),
        allow_insecure: true,
    })
    .unwrap();

    let provider = ProviderStub::start(Script::ok(json!([]))).await;
    let keys = std::sync::Arc::new(OwnKeys::new(
        OwnProvider::ALL,
        std::sync::Arc::new(RedisDirectory::new(store.clone(), &prefix)),
        std::sync::Arc::new(reader),
        Checker::for_stub_servers_only(
            OwnProvider::ALL
                .into_iter()
                .map(|p| (p, provider.base.clone()))
                .collect(),
            Duration::from_millis(400),
        )
        .unwrap(),
        Duration::from_secs(60),
    ));
    let router =
        adam_gateway::own_keys::internal::router(keys.clone(), std::sync::Arc::new(FakeAuth));
    let check = |version: u64| {
        let router = router.clone();
        async move {
            call(
                &router,
                "PUT",
                "/internal/own-keys/real-person/openai",
                Some(&json!({"vaultId": VID, "version": version, "dailyTokens": 7})),
                None,
            )
            .await
        }
    };
    // A 200 list that echoes the key in a model id and in a name; a wrong key; a provider error; a vault that is broken.
    provider
        .say(Script::ok(json!([
            {"id": "gpt-4.1", "name": format!("GPT {PLANTED}")},
            {"id": format!("echo-{PLANTED}")}
        ])))
        .await;
    let mut seen = vec![("200 list echoing the key", check(1).await)];
    provider.say(echoing(401)).await;
    seen.push(("wrong key", check(1).await));
    provider.say(echoing(500)).await;
    seen.push(("provider error", check(1).await));
    seen.push(("broken vault", check(2).await));
    assert_eq!(
        seen.iter().map(|(_, a)| a.status).collect::<Vec<_>>(),
        [200, 422, 422, 503]
    );
    for (what, answer) in &seen {
        assert_clean(what, &String::from_utf8_lossy(&answer.raw));
    }
    // Everything the store holds for the person, of every type.
    let mut stored = String::new();
    for key in store.scan_keys(&format!("{prefix}*")).await.unwrap() {
        let mut kind = redis::cmd("TYPE");
        kind.arg(&key);
        let kind: String = store.command(&kind).await.unwrap();
        let command = match kind.as_str() {
            "hash" => "HGETALL",
            "set" => "SMEMBERS",
            _ => "GET",
        };
        let mut read = redis::cmd(command);
        read.arg(&key);
        let value: redis::Value = store.command(&read).await.unwrap();
        stored.push_str(&format!("{key} {value:?}\n"));
    }
    assert!(
        stored.contains("real-person"),
        "the entry is in the store: {stored}"
    );
    assert_clean("the Redis directory", &stored);
    assert_clean("Debug", &format!("{keys:?}"));
    for key in store.scan_keys(&format!("{prefix}*")).await.unwrap() {
        let mut del = redis::cmd("DEL");
        del.arg(key);
        let _: u64 = store.command(&del).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    telemetry.assert_never_recorded(&[PLANTED, "PLANTED"]).await;
    telemetry.assert_fields_allowed().await;
}

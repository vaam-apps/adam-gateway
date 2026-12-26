//! The Redis adapter of the response store (ADR-AG-0001): every key of a response ends with the retention, an account never
//! meets another's keys, `purge-account` removes one account's keys and no other, and the whole gateway works over it. As the
//! other Redis tests of the repository, it uses `ANOTHER_TEST_REDIS_URL` (and `ANOTHER_TEST_REDIS_CLUSTER_URL` for a cluster);
//! without a server it is skipped, and fails when `ANOTHER_TEST_REQUIRE_REDIS` is set (CI sets it).
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use adam_gateway::redis_store::RedisStore;
use adam_gateway::store::{Marker, RedisResponseStore, ResponseStore, StoredResponse};
use common::{Options, entry, start};
use serde_json::{Value, json};

const RETENTION: Duration = Duration::from_secs(2_592_000);

fn url() -> String {
    std::env::var("ANOTHER_TEST_REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379/".to_owned())
}

/// A prefix of its own, so a run never meets another's keys. The counter keeps two tests of one process apart even when
/// they read the clock at the same instant.
fn prefix() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        "gwtest-{}-{}-{}:",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

/// The server, or `None` (skipped) when there is none and nothing requires one.
async fn connect(url: &str, prefix: &str, cluster: bool) -> Option<RedisStore> {
    match RedisStore::connect(url, prefix, Duration::from_millis(500), None, cluster).await {
        Ok(store) => Some(store),
        Err(_) => {
            assert!(
                std::env::var("ANOTHER_TEST_REQUIRE_REDIS").is_err(),
                "ANOTHER_TEST_REQUIRE_REDIS is set and Redis does not answer at {url}"
            );
            eprintln!("skipped: no Redis at {url}");
            None
        }
    }
}

fn record(id: &str) -> StoredResponse {
    StoredResponse {
        response: json!({"id": id, "object": "response", "status": "completed", "output": []}),
        instructions: Some("be brief".to_owned()),
        model: "m".to_owned(),
        provider: "p".to_owned(),
        provider_model: None,
        background: false,
        previous: None,
    }
}

async fn suite(redis: RedisStore, prefix: String) {
    let store = RedisResponseStore::new(redis, prefix.clone(), RETENTION);
    let items = [json!({"id": "msg_1", "type": "message", "role": "user", "content": "hi"})];
    store
        .put("acc_a", "resp_1", &record("resp_1"), &items)
        .await
        .unwrap();

    // Read back, and another account finds nothing.
    assert_eq!(
        store.get("acc_a", "resp_1").await.unwrap().unwrap(),
        record("resp_1")
    );
    assert_eq!(
        store.input_items("acc_a", "resp_1").await.unwrap().unwrap(),
        items
    );
    assert!(store.get("acc_b", "resp_1").await.unwrap().is_none());
    assert!(
        store
            .input_items("acc_b", "resp_1")
            .await
            .unwrap()
            .is_none()
    );
    assert!(!store.delete("acc_b", "resp_1").await.unwrap());
    assert!(store.get("acc_a", "resp_1").await.unwrap().is_some());

    // The keys are `{prefix}{account}:{id}`, and every key of a response has the retention as its TTL.
    for key in [
        store.key("acc_a", "resp_1"),
        store.input_key("acc_a", "resp_1"),
    ] {
        assert!(key.starts_with(&format!("{prefix}acc_a:resp_1")), "{key}");
        let ttl = store.ttl(&key).await.unwrap();
        assert!(
            (RETENTION.as_secs() - 60..=RETENTION.as_secs()).contains(&u64::try_from(ttl).unwrap()),
            "{key} has TTL {ttl}"
        );
    }

    // Purge removes one account's keys and no other's, even an account whose id starts with it and a colon.
    for account in ["acc_p", "acc_p:q", "acc_r"] {
        for id in ["resp_1", "resp_2"] {
            store.put(account, id, &record(id), &items).await.unwrap();
        }
    }
    assert_eq!(store.purge_account("acc_p").await.unwrap(), 4);
    assert!(store.get("acc_p", "resp_1").await.unwrap().is_none());
    assert!(
        store
            .input_items("acc_p", "resp_2")
            .await
            .unwrap()
            .is_none()
    );
    for account in ["acc_p:q", "acc_r", "acc_a"] {
        assert!(
            store.get(account, "resp_1").await.unwrap().is_some(),
            "{account} lost a response to another account's purge"
        );
    }
    assert_eq!(store.purge_account("acc_p").await.unwrap(), 0);
    assert_eq!(store.purge_account("acc_p:q").await.unwrap(), 4);

    // Delete takes both keys.
    assert!(store.delete("acc_a", "resp_1").await.unwrap());
    assert!(store.get("acc_a", "resp_1").await.unwrap().is_none());
    assert_eq!(store.purge_account("acc_a").await.unwrap(), 0);
    assert_eq!(store.purge_account("acc_r").await.unwrap(), 4);

    // A background response's event log, heartbeat and cancel flag are keys of the account too, with the retention.
    store
        .put("acc_bg", "resp_bg", &record("resp_bg"), &items)
        .await
        .unwrap();
    assert!(
        store
            .events("acc_bg", "resp_bg", 0, 10)
            .await
            .unwrap()
            .is_empty()
    );
    for n in 0..5 {
        store
            .append_event("acc_bg", "resp_bg", &format!("{{\"n\":{n}}}"))
            .await
            .unwrap();
    }
    assert_eq!(
        store.events("acc_bg", "resp_bg", 1, 2).await.unwrap(),
        ["{\"n\":1}", "{\"n\":2}"]
    );
    assert_eq!(
        store
            .events("acc_bg", "resp_bg", 4, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        store
            .events("acc_bg", "resp_bg", 9, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .events("acc_other", "resp_bg", 0, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .marker("acc_bg", "resp_bg", Marker::Heartbeat)
            .await
            .unwrap(),
        None
    );
    store
        .set_marker("acc_bg", "resp_bg", Marker::Heartbeat, 1_790_000_000_123)
        .await
        .unwrap();
    store
        .set_marker("acc_bg", "resp_bg", Marker::Cancel, 1)
        .await
        .unwrap();
    assert_eq!(
        store
            .marker("acc_bg", "resp_bg", Marker::Heartbeat)
            .await
            .unwrap(),
        Some(1_790_000_000_123)
    );
    assert_eq!(
        store
            .marker("acc_other", "resp_bg", Marker::Cancel)
            .await
            .unwrap(),
        None
    );
    for suffix in ["#events", "#beat", "#cancel"] {
        let key = format!("{}{suffix}", store.key("acc_bg", "resp_bg"));
        let ttl = store.ttl(&key).await.unwrap();
        assert!(
            (RETENTION.as_secs() - 60..=RETENTION.as_secs()).contains(&u64::try_from(ttl).unwrap()),
            "{key} has TTL {ttl}"
        );
    }
    // A purge of another account leaves them; a purge of this one takes all five keys.
    assert_eq!(store.purge_account("acc_b").await.unwrap(), 0);
    assert_eq!(
        store
            .events("acc_bg", "resp_bg", 0, 10)
            .await
            .unwrap()
            .len(),
        5
    );
    assert_eq!(store.purge_account("acc_bg").await.unwrap(), 5);
    assert!(
        store
            .events("acc_bg", "resp_bg", 0, 10)
            .await
            .unwrap()
            .is_empty()
    );
    // A delete takes them too.
    store
        .put("acc_bg", "resp_bg2", &record("resp_bg2"), &items)
        .await
        .unwrap();
    store
        .append_event("acc_bg", "resp_bg2", "{}")
        .await
        .unwrap();
    store
        .set_marker("acc_bg", "resp_bg2", Marker::Cancel, 1)
        .await
        .unwrap();
    assert!(store.delete("acc_bg", "resp_bg2").await.unwrap());
    assert!(
        store
            .events("acc_bg", "resp_bg2", 0, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .marker("acc_bg", "resp_bg2", Marker::Cancel)
            .await
            .unwrap(),
        None
    );
    assert_eq!(store.purge_account("acc_bg").await.unwrap(), 0);
}

#[tokio::test]
async fn the_redis_store_keeps_the_account_in_every_key_and_a_ttl_on_each() {
    let prefix = prefix();
    let Some(redis) = connect(&url(), &prefix, false).await else {
        return;
    };
    suite(redis, prefix).await;
}

#[tokio::test]
async fn the_redis_store_works_on_a_cluster() {
    let Ok(url) = std::env::var("ANOTHER_TEST_REDIS_CLUSTER_URL") else {
        assert!(
            std::env::var("ANOTHER_TEST_REQUIRE_REDIS").is_err(),
            "ANOTHER_TEST_REQUIRE_REDIS is set and ANOTHER_TEST_REDIS_CLUSTER_URL is not"
        );
        eprintln!("skipped: no ANOTHER_TEST_REDIS_CLUSTER_URL");
        return;
    };
    let prefix = prefix();
    let Some(redis) = connect(&url, &prefix, true).await else {
        return;
    };
    // Enough accounts that the keys land on every primary: the purge scans each of them.
    let store = RedisResponseStore::new(redis.clone(), prefix.clone(), RETENTION);
    let accounts: Vec<String> = (0..24).map(|n| format!("acc_{n}")).collect();
    for account in &accounts {
        for id in ["resp_1", "resp_2", "resp_3"] {
            store.put(account, id, &record(id), &[]).await.unwrap();
        }
    }
    assert_eq!(store.purge_account("acc_7").await.unwrap(), 6);
    assert!(store.get("acc_7", "resp_1").await.unwrap().is_none());
    for account in accounts.iter().filter(|a| *a != "acc_7") {
        assert!(
            store.get(account, "resp_3").await.unwrap().is_some(),
            "{account}"
        );
    }
    for account in accounts.iter().filter(|a| *a != "acc_7") {
        assert_eq!(store.purge_account(account).await.unwrap(), 6, "{account}");
    }
    suite(redis, prefix).await;
}

#[tokio::test]
async fn the_gateway_stores_and_serves_a_response_over_redis() {
    let prefix = prefix();
    let Some(redis) = connect(&url(), &prefix, false).await else {
        return;
    };
    let store = Arc::new(RedisResponseStore::new(redis, prefix, RETENTION));
    let harness = start(Options {
        responses: Some(store.clone()),
        models: Some(vec![entry("m-json", "json-model", &["text"])]),
        ..Options::default()
    })
    .await;
    let account = |method, path: &str, who: &str| {
        harness
            .client
            .request(method, format!("{}{path}", harness.base))
            .header("x-edge-verified", "1")
            .header("x-account-id", who)
    };
    let created = account(reqwest::Method::POST, "/openai/v1/responses", "acc_a")
        .json(&json!({"model": "m-json", "input": "hi", "metadata": {"stub_id": "resp_redis"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200);
    let answer: Value = created.json().await.unwrap();
    let mut got = None;
    for _ in 0..200 {
        let response = account(
            reqwest::Method::GET,
            "/openai/v1/responses/resp_redis",
            "acc_a",
        )
        .send()
        .await
        .unwrap();
        if response.status() == 200 {
            got = Some(response.json::<Value>().await.unwrap());
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(got.expect("stored in Redis"), answer);
    let foreign = account(
        reqwest::Method::GET,
        "/openai/v1/responses/resp_redis",
        "acc_b",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(foreign.status(), 404);
    for key in [
        store.key("acc_a", "resp_redis"),
        store.input_key("acc_a", "resp_redis"),
    ] {
        assert!(store.ttl(&key).await.unwrap() > 0, "{key} has no TTL");
    }
}

/// The binary's `purge-account`: it reads the file, deletes the account's keys and its debits waiting in the outbox
/// (ADR-AG-0003), and prints how many went.
#[tokio::test]
async fn the_purge_account_command_removes_one_accounts_keys() {
    use adam_gateway::debit::Batch;
    use adam_gateway::debit_outbox::{Entry, OutboxStore, Reason, RedisOutbox};
    let prefix = prefix();
    let Some(redis) = connect(&url(), &prefix, false).await else {
        return;
    };
    let store = RedisResponseStore::new(redis.clone(), prefix.clone(), RETENTION);
    // The outbox's prefix beside the store's: neither starts the other.
    let debits = format!("{}-debits:", prefix.trim_end_matches(':'));
    let outbox = RedisOutbox::new(redis, debits.clone());
    for account in ["acc_a", "acc_b"] {
        store
            .put(account, "resp_1", &record("resp_1"), &[])
            .await
            .unwrap();
        let now = chrono::Utc::now();
        let batch = Batch {
            budget: None,
            event_id: format!("ev-{account}"),
            owner: account.to_owned(),
            member: account.to_owned(),
            model: "m".to_owned(),
            occurred_at: now,
            meters: Vec::new(),
        };
        outbox
            .put(
                &Entry::new(batch, Reason::Dropped, None, now),
                None,
                now,
                Duration::from_secs(600),
            )
            .await
            .unwrap();
    }

    let dir = tempfile::tempdir().unwrap();
    let secrets = dir.path();
    for (name, value) in [
        ("provider-deepinfra/apiKey", "k"),
        ("provider-llama/apiKey", "k"),
        ("provider-speech/apiKey", "k"),
        ("provider-tts/apiKey", "k"),
        ("provider-fireworks/apiKey", "k"),
        ("provider-mistral/apiKey", "k"),
        ("provider-gemini/apiKey", "k"),
        ("provider-anthropic/apiKey", "k"),
        ("otel/authorization", "Bearer t"),
        ("files-s3/accessKeyId", "k"),
        ("files-s3/secretAccessKey", "k"),
        ("responses-redis/url", &format!("{}\n", url())),
    ] {
        let path = secrets.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, value).unwrap();
    }
    let text = include_str!("../config.example.yaml")
        .replace("/secrets/", &format!("{}/", secrets.display()));
    let flush = "      flushSecs: 20              # how long a stop waits for the queue to empty (0 to 120)\n";
    assert!(text.contains(flush), "the example's debit section moved");
    let text = text.replace(
        flush,
        &format!("{flush}      outbox: {{ keyPrefix: '{debits}' }}\n"),
    );
    let config = format!(
        "{text}\nresponses:\n  store: {{ redis: {{ url: {{ file: {}/responses-redis/url }}, keyPrefix: '{prefix}' }} }}\n",
        secrets.display()
    );
    let file = secrets.join("config.yaml");
    std::fs::write(&file, config).unwrap();

    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_adam-gateway"))
            .arg("--config")
            .arg(&file)
            .args(args)
            .output()
            .unwrap()
    };
    let output = tokio::task::spawn_blocking({
        let file = file.clone();
        move || {
            std::process::Command::new(env!("CARGO_BIN_EXE_adam-gateway"))
                .arg("--config")
                .arg(&file)
                .args(["purge-account", "acc_a"])
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "3");
    assert!(store.get("acc_a", "resp_1").await.unwrap().is_none());
    assert!(store.get("acc_b", "resp_1").await.unwrap().is_some());
    assert!(outbox.get("ev-acc_a").await.unwrap().is_none());
    assert!(outbox.get("ev-acc_b").await.unwrap().is_some());

    // A usage mistake is exit 2, and deletes nothing.
    let usage = run(&["purge-account"]);
    assert_eq!(usage.status.code(), Some(2));
    let unknown = run(&["wipe"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert!(store.get("acc_b", "resp_1").await.unwrap().is_some());
    store.purge_account("acc_b").await.unwrap();
    OutboxStore::purge_account(&outbox, "acc_b").await.unwrap();
}

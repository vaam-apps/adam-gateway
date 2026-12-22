//! The call path's writes in Redis: each is one script, so it cannot overwrite a cap, a state or a `forget`, and a call that ends
//! after a `forget` writes nothing back. Needs `ANOTHER_TEST_REDIS_URL` (skipped without; fails when
//! `ANOTHER_TEST_REQUIRE_REDIS` is set, as CI sets it).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use adam_gateway::own_keys::OwnProvider;
use adam_gateway::own_keys::call::{OwnMeter, RedisMeter, Use};
use adam_gateway::own_keys::directory::{DirEntry, KeyState, OwnKeyDirectory, RedisDirectory};
use adam_gateway::own_keys::name::OwnModel;
use adam_gateway::redis_store::RedisStore;

async fn connect() -> Option<(RedisDirectory, RedisMeter)> {
    let url = std::env::var("ANOTHER_TEST_REDIS_URL")
        .unwrap_or_else(|_| "redis://127.0.0.1:6379/".into());
    let prefix = format!(
        "gwtest-owncalls-{}-{}:",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    match RedisStore::connect(&url, &prefix, Duration::from_millis(500), None, false).await {
        Ok(store) => {
            let store = Arc::new(store);
            Some((
                RedisDirectory::new(store.clone(), &prefix),
                RedisMeter::new(store, &prefix),
            ))
        }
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

fn entry(version: u64, cap: Option<u64>) -> DirEntry {
    DirEntry {
        vault_id: "0123456789abcdef0123456789abcdef".to_owned(),
        version,
        models: vec![OwnModel {
            name: "own.openai.gpt-4.1".into(),
            id: "gpt-4.1".into(),
            // The words a script that patched the text carelessly would trip on.
            label: r#"x "last_used_at":null "state":"ready" "version":9"#.into(),
        }],
        state: KeyState::Ready,
        cap,
        last_used_at: None,
    }
}

fn used(tokens: u64, at: i64) -> Use<'static> {
    Use {
        name: "own.openai.gpt-4.1",
        day: "20261222",
        month: "2026-12",
        tokens,
        at,
    }
}

#[tokio::test]
async fn a_use_is_counted_once_in_the_day_and_the_month_and_moves_last_use_forward_only() {
    let Some((dir, meter)) = connect().await else {
        return;
    };
    dir.put("a", OwnProvider::Openai, &entry(3, Some(500)))
        .await
        .unwrap();
    assert!(
        meter
            .record_use("a", OwnProvider::Openai, &used(10, 100))
            .await
            .unwrap()
    );
    assert!(
        meter
            .record_use("a", OwnProvider::Openai, &used(5, 50))
            .await
            .unwrap()
    );
    assert_eq!(
        meter
            .day_tokens("a", OwnProvider::Openai, "20261222")
            .await
            .unwrap(),
        15
    );
    assert_eq!(
        dir.day_tokens("a", OwnProvider::Openai, "20261222")
            .await
            .unwrap(),
        15
    );
    assert_eq!(
        dir.served("a", "2026-12").await.unwrap()["own.openai.gpt-4.1"],
        15
    );
    let held = dir.get("a", OwnProvider::Openai).await.unwrap().unwrap();
    // Last use is the later of the two; the cap, the version, the state and the models are what they were.
    assert_eq!(held.last_used_at, Some(100));
    assert_eq!(
        (held.cap, held.version, held.state),
        (Some(500), 3, KeyState::Ready)
    );
    assert_eq!(held.models, entry(3, None).models);
}

#[tokio::test]
async fn a_use_after_a_forget_writes_nothing_back() {
    let Some((dir, meter)) = connect().await else {
        return;
    };
    dir.put("a", OwnProvider::Openai, &entry(1, None))
        .await
        .unwrap();
    dir.remove("a", OwnProvider::Openai, "20261222")
        .await
        .unwrap();
    assert!(
        !meter
            .record_use("a", OwnProvider::Openai, &used(10, 100))
            .await
            .unwrap()
    );
    assert_eq!(
        dir.day_tokens("a", OwnProvider::Openai, "20261222")
            .await
            .unwrap(),
        0
    );
    assert!(dir.served("a", "2026-12").await.unwrap().is_empty());
    assert!(dir.get("a", OwnProvider::Openai).await.unwrap().is_none());
    // And after forget all, the meter of the month is not made again.
    dir.put("a", OwnProvider::Openai, &entry(1, None))
        .await
        .unwrap();
    assert!(
        meter
            .record_use("a", OwnProvider::Openai, &used(10, 100))
            .await
            .unwrap()
    );
    dir.remove_person("a", "20261222").await.unwrap();
    assert!(
        !meter
            .record_use("a", OwnProvider::Openai, &used(10, 100))
            .await
            .unwrap()
    );
    assert!(dir.served("a", "2026-12").await.unwrap().is_empty());
}

#[tokio::test]
async fn a_refusal_names_a_version_and_a_use_never_overwrites_a_cap_set_meanwhile() {
    let Some((dir, meter)) = connect().await else {
        return;
    };
    dir.put("a", OwnProvider::Openai, &entry(2, None))
        .await
        .unwrap();
    // A 401 to version 1 does not refuse version 2.
    assert!(!meter.refuse("a", OwnProvider::Openai, 1).await.unwrap());
    assert_eq!(
        dir.get("a", OwnProvider::Openai)
            .await
            .unwrap()
            .unwrap()
            .state,
        KeyState::Ready
    );
    assert!(meter.refuse("a", OwnProvider::Openai, 2).await.unwrap());
    let held = dir.get("a", OwnProvider::Openai).await.unwrap().unwrap();
    assert_eq!(held.state, KeyState::Refused);
    assert_eq!(
        held.models,
        entry(2, None).models,
        "the models are as they were"
    );
    // Many uses racing a cap change: the cap that was set is the cap that is read, and every use is counted.
    dir.put("b", OwnProvider::Openai, &entry(1, None))
        .await
        .unwrap();
    let meter = Arc::new(meter);
    let mut tasks = Vec::new();
    for i in 0..40_i64 {
        let meter = Arc::clone(&meter);
        tasks.push(tokio::spawn(async move {
            meter
                .record_use("b", OwnProvider::Openai, &used(1, 1000 + i))
                .await
                .unwrap()
        }));
    }
    for cap in [10, 20, 30] {
        dir.set_cap("b", OwnProvider::Openai, Some(cap))
            .await
            .unwrap();
    }
    for task in tasks {
        assert!(task.await.unwrap());
    }
    assert_eq!(
        meter
            .day_tokens("b", OwnProvider::Openai, "20261222")
            .await
            .unwrap(),
        40
    );
    let held = dir.get("b", OwnProvider::Openai).await.unwrap().unwrap();
    assert_eq!(held.cap, Some(30), "a use did not overwrite the cap");
}

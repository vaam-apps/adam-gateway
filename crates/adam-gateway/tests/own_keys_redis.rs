//! The Redis adapter of the own-key directory: an entry, its cap, its state, the day's counter and the month's meter, kept apart
//! per person, erased by `forget`, and never holding a key. As the other Redis tests of the repository it uses
//! `ANOTHER_TEST_REDIS_URL`; without a server it is skipped, and fails when `ANOTHER_TEST_REQUIRE_REDIS` is set (CI sets it).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use adam_gateway::own_keys::OwnProvider;
use adam_gateway::own_keys::directory::{DirEntry, KeyState, OwnKeyDirectory, RedisDirectory};
use adam_gateway::own_keys::name::OwnModel;
use adam_gateway::redis_store::RedisStore;

fn prefix() -> String {
    format!(
        "gwtest-ownkeys-{}-{}:",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

async fn connect() -> Option<(RedisDirectory, Arc<RedisStore>, String)> {
    let url = std::env::var("ANOTHER_TEST_REDIS_URL")
        .unwrap_or_else(|_| "redis://127.0.0.1:6379/".into());
    let prefix = prefix();
    match RedisStore::connect(&url, &prefix, Duration::from_millis(500), None, false).await {
        Ok(store) => {
            let store = Arc::new(store);
            Some((RedisDirectory::new(store.clone(), &prefix), store, prefix))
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

fn entry(version: u64) -> DirEntry {
    DirEntry {
        vault_id: "0123456789abcdef0123456789abcdef".to_owned(),
        version,
        models: vec![OwnModel {
            name: "own.openai.gpt-4.1".into(),
            id: "gpt-4.1".into(),
            label: "GPT 4.1".into(),
        }],
        state: KeyState::Ready,
        cap: None,
        last_used_at: None,
    }
}

#[tokio::test]
async fn an_entry_is_kept_changed_and_read_back_for_that_person_alone() {
    let Some((dir, _store, _)) = connect().await else {
        return;
    };
    assert!(dir.get("a", OwnProvider::Openai).await.unwrap().is_none());
    dir.put("a", OwnProvider::Openai, &entry(2)).await.unwrap();
    dir.put("b", OwnProvider::Openai, &entry(7)).await.unwrap();
    assert_eq!(
        dir.get("a", OwnProvider::Openai).await.unwrap().unwrap(),
        entry(2)
    );
    assert_eq!(
        dir.get("b", OwnProvider::Openai)
            .await
            .unwrap()
            .unwrap()
            .version,
        7
    );
    assert!(dir.get("a", OwnProvider::Mistral).await.unwrap().is_none());
    assert_eq!(dir.all("a").await.unwrap().len(), 1);

    assert!(
        dir.set_cap("a", OwnProvider::Openai, Some(500))
            .await
            .unwrap()
    );
    assert!(
        !dir.set_cap("a", OwnProvider::Mistral, Some(500))
            .await
            .unwrap()
    );
    assert!(
        dir.set_state("a", OwnProvider::Openai, KeyState::Refused)
            .await
            .unwrap()
    );
    dir.touch("a", OwnProvider::Openai, 100).await.unwrap();
    dir.touch("a", OwnProvider::Openai, 50).await.unwrap();
    let held = dir.get("a", OwnProvider::Openai).await.unwrap().unwrap();
    assert_eq!(
        (held.cap, held.state, held.last_used_at),
        (Some(500), KeyState::Refused, Some(100)),
        "a use never moves back"
    );
    assert_eq!(
        dir.get("b", OwnProvider::Openai)
            .await
            .unwrap()
            .unwrap()
            .cap,
        None
    );
}

#[tokio::test]
async fn the_counters_count_and_forget_erases_them() {
    let Some((dir, _store, _)) = connect().await else {
        return;
    };
    dir.put("a", OwnProvider::Openai, &entry(1)).await.unwrap();
    for (name, n) in [
        ("own.openai.gpt-4.1", 10),
        ("own.openai.gpt-4.1", 5),
        ("own.openai.mini", 3),
    ] {
        dir.add_tokens("a", OwnProvider::Openai, name, "20261222", "2026-12", n)
            .await
            .unwrap();
    }
    dir.add_tokens(
        "b",
        OwnProvider::Openai,
        "own.openai.gpt-4.1",
        "20261222",
        "2026-12",
        99,
    )
    .await
    .unwrap();
    assert_eq!(
        dir.day_tokens("a", OwnProvider::Openai, "20261222")
            .await
            .unwrap(),
        18
    );
    assert_eq!(
        dir.day_tokens("a", OwnProvider::Openai, "20261221")
            .await
            .unwrap(),
        0
    );
    let served = dir.served("a", "2026-12").await.unwrap();
    assert_eq!(served["own.openai.gpt-4.1"], 15);
    assert_eq!(served["own.openai.mini"], 3);
    assert!(dir.served("a", "2026-11").await.unwrap().is_empty());

    // Forget of one provider drops its entry and today's counter; the month's meter stays.
    dir.remove("a", OwnProvider::Openai, "20261222")
        .await
        .unwrap();
    assert!(dir.get("a", OwnProvider::Openai).await.unwrap().is_none());
    assert_eq!(
        dir.day_tokens("a", OwnProvider::Openai, "20261222")
            .await
            .unwrap(),
        0
    );
    assert_eq!(dir.served("a", "2026-12").await.unwrap().len(), 2);
    // Forget all erases the meter too, and only that person's.
    dir.put("a", OwnProvider::Mistral, &entry(1)).await.unwrap();
    dir.remove_person("a", "20261222").await.unwrap();
    assert!(dir.all("a").await.unwrap().is_empty());
    assert!(dir.served("a", "2026-12").await.unwrap().is_empty());
    assert_eq!(
        dir.served("b", "2026-12").await.unwrap()["own.openai.gpt-4.1"],
        99
    );
}

#[tokio::test]
async fn what_is_stored_holds_no_key_and_an_unreadable_entry_is_a_store_error() {
    let Some((dir, store, prefix)) = connect().await else {
        return;
    };
    dir.put("a", OwnProvider::Openai, &entry(1)).await.unwrap();
    let raw = store
        .get_bytes(&format!("{prefix}own:{{a}}:k:openai"))
        .await
        .unwrap()
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    let mut members: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
    members.sort();
    assert_eq!(
        members,
        [
            "cap",
            "last_used_at",
            "models",
            "state",
            "vault_id",
            "version"
        ],
        "the directory has no member that could hold a key"
    );
    // An entry that does not parse is never "no key" and never "no cap".
    let mut set = redis::cmd("SET");
    set.arg(format!("{prefix}own:{{a}}:k:openai"))
        .arg("garbage");
    store.command::<()>(&set).await.unwrap();
    assert!(dir.get("a", OwnProvider::Openai).await.is_err());
    assert!(dir.set_cap("a", OwnProvider::Openai, None).await.is_err());
    assert!(dir.all("a").await.is_err());
}

#[tokio::test]
async fn a_store_that_is_not_there_is_an_error_never_an_empty_answer() {
    let result = RedisStore::connect(
        "redis://127.0.0.1:1/",
        "x:",
        Duration::from_millis(200),
        None,
        false,
    )
    .await;
    assert!(result.is_err(), "nothing listens there");
}

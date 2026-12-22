//! The Redis adapter of the own-key directory: an entry, its cap, its state, the day's counter and the month's meter, kept apart
//! per person, erased by `forget`, never holding a key, and never undone by a change that raced it. As the other Redis tests of
//! the repository it uses `ANOTHER_TEST_REDIS_URL`; without a server it is skipped, and fails when `ANOTHER_TEST_REQUIRE_REDIS`
//! is set (CI sets it).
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

async fn connect() -> Option<(Arc<RedisDirectory>, Arc<RedisStore>, String)> {
    let url = std::env::var("ANOTHER_TEST_REDIS_URL")
        .unwrap_or_else(|_| "redis://127.0.0.1:6379/".into());
    let prefix = prefix();
    match RedisStore::connect(&url, &prefix, Duration::from_millis(500), None, false).await {
        Ok(store) => {
            let store = Arc::new(store);
            Some((
                Arc::new(RedisDirectory::new(store.clone(), &prefix)),
                store,
                prefix,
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

/// Store `entry` as a check does: read the stamp, write against it.
async fn check(
    dir: &RedisDirectory,
    person: &str,
    provider: OwnProvider,
    entry: &DirEntry,
) -> bool {
    let (_, stamp) = dir.get_stamped(person, provider).await.unwrap();
    dir.put_checked(person, provider, stamp, entry)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_entry_is_kept_changed_and_read_back_for_that_person_alone() {
    let Some((dir, _store, _)) = connect().await else {
        return;
    };
    assert!(dir.get("a", OwnProvider::Openai).await.unwrap().is_none());
    assert!(check(&dir, "a", OwnProvider::Openai, &entry(2)).await);
    assert!(check(&dir, "b", OwnProvider::Openai, &entry(7)).await);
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

/// A check stores only if nothing changed since it read: each change that races it wins, and the check stores nothing.
#[tokio::test]
async fn a_check_never_undoes_a_change_that_came_in_while_it_ran() {
    let Some((dir, _store, _)) = connect().await else {
        return;
    };
    let p = OwnProvider::Openai;
    assert!(check(&dir, "a", p, &entry(1)).await);
    let mut checked = entry(2);
    checked.cap = Some(9);

    // A cap set during the check.
    let (_, stamp) = dir.get_stamped("a", p).await.unwrap();
    assert!(dir.set_cap("a", p, Some(5)).await.unwrap());
    assert!(!dir.put_checked("a", p, stamp, &checked).await.unwrap());
    let held = dir.get("a", p).await.unwrap().unwrap();
    assert_eq!((held.version, held.cap), (1, Some(5)));

    // A refusal of the key during the check.
    let (_, stamp) = dir.get_stamped("a", p).await.unwrap();
    assert!(dir.set_state("a", p, KeyState::Refused).await.unwrap());
    assert!(!dir.put_checked("a", p, stamp, &checked).await.unwrap());
    assert_eq!(
        dir.get("a", p).await.unwrap().unwrap().state,
        KeyState::Refused
    );

    // A forget during the check of an entry that exists.
    let (_, stamp) = dir.get_stamped("a", p).await.unwrap();
    dir.remove("a", p).await.unwrap();
    assert!(!dir.put_checked("a", p, stamp, &checked).await.unwrap());
    assert!(dir.get("a", p).await.unwrap().is_none(), "a forget wins");

    // A forget during the first check, when there was no entry to change.
    let (none, stamp) = dir.get_stamped("a", p).await.unwrap();
    assert!(none.is_none());
    dir.remove("a", p).await.unwrap();
    assert!(!dir.put_checked("a", p, stamp, &checked).await.unwrap());
    assert!(dir.get("a", p).await.unwrap().is_none());

    // Account deletion during a check, of a person that held other keys, and of one that held none.
    assert!(check(&dir, "a", OwnProvider::Mistral, &entry(1)).await);
    let (_, stamp) = dir.get_stamped("a", p).await.unwrap();
    dir.remove_person("a").await.unwrap();
    assert!(!dir.put_checked("a", p, stamp, &checked).await.unwrap());
    assert!(dir.all("a").await.unwrap().is_empty(), "nothing came back");
    let (_, stamp) = dir.get_stamped("nobody", p).await.unwrap();
    dir.remove_person("nobody").await.unwrap();
    assert!(!dir.put_checked("nobody", p, stamp, &checked).await.unwrap());

    // Another check that stored first: the second from the same stamp stores nothing.
    let (_, first) = dir.get_stamped("c", p).await.unwrap();
    let (_, second) = dir.get_stamped("c", p).await.unwrap();
    assert!(dir.put_checked("c", p, first, &entry(1)).await.unwrap());
    assert!(!dir.put_checked("c", p, second, &entry(2)).await.unwrap());
    assert_eq!(dir.get("c", p).await.unwrap().unwrap().version, 1);

    // A use during the check changes nothing the check read, and the last use is kept across it.
    let (_, stamp) = dir.get_stamped("c", p).await.unwrap();
    dir.touch("c", p, 77).await.unwrap();
    assert!(dir.put_checked("c", p, stamp, &entry(3)).await.unwrap());
    let held = dir.get("c", p).await.unwrap().unwrap();
    assert_eq!((held.version, held.last_used_at), (3, Some(77)));
}

#[tokio::test]
async fn the_counters_count_and_forget_erases_them() {
    let Some((dir, _store, _)) = connect().await else {
        return;
    };
    assert!(check(&dir, "a", OwnProvider::Openai, &entry(1)).await);
    assert!(check(&dir, "b", OwnProvider::Openai, &entry(1)).await);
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

    // Forget of one provider drops its entry and every day of its counter; the month's meter stays.
    dir.add_tokens(
        "a",
        OwnProvider::Openai,
        "own.openai.mini",
        "20261221",
        "2026-12",
        1,
    )
    .await
    .unwrap();
    dir.remove("a", OwnProvider::Openai).await.unwrap();
    assert!(dir.get("a", OwnProvider::Openai).await.unwrap().is_none());
    for day in ["20261221", "20261222"] {
        assert_eq!(
            dir.day_tokens("a", OwnProvider::Openai, day).await.unwrap(),
            0
        );
    }
    assert_eq!(dir.served("a", "2026-12").await.unwrap().len(), 2);
    // Tokens that arrive for a key that is gone are not counted.
    dir.add_tokens(
        "a",
        OwnProvider::Openai,
        "own.openai.late",
        "20261222",
        "2026-12",
        7,
    )
    .await
    .unwrap();
    assert_eq!(dir.served("a", "2026-12").await.unwrap().len(), 2);
    // Forget all erases the meter too, and only that person's.
    assert!(check(&dir, "a", OwnProvider::Mistral, &entry(1)).await);
    dir.remove_person("a").await.unwrap();
    assert!(dir.all("a").await.unwrap().is_empty());
    assert!(dir.served("a", "2026-12").await.unwrap().is_empty());
    assert_eq!(
        dir.served("b", "2026-12").await.unwrap()["own.openai.gpt-4.1"],
        99
    );
}

/// Counting while the person is forgotten: whatever the order, nothing of the person is left but the epoch.
#[tokio::test]
async fn forget_all_finds_every_month_whatever_races_it() {
    let Some((dir, store, prefix)) = connect().await else {
        return;
    };
    for round in 0..20 {
        let person = format!("racer{round}");
        assert!(check(&dir, &person, OwnProvider::Openai, &entry(1)).await);
        let mut tasks = Vec::new();
        for n in 0..40 {
            if n == 20 {
                let (dir, person) = (dir.clone(), person.clone());
                tasks.push(tokio::spawn(async move {
                    dir.remove_person(&person).await.unwrap();
                }));
            }
            let (dir, person) = (dir.clone(), person.clone());
            tasks.push(tokio::spawn(async move {
                let month = format!("2026-{:02}", 1 + n % 12);
                dir.add_tokens(
                    &person,
                    OwnProvider::Openai,
                    "own.openai.m",
                    "20261222",
                    &month,
                    1,
                )
                .await
                .unwrap();
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        let left = store
            .scan_keys(&format!("{prefix}own:{{{person}}}:*"))
            .await
            .unwrap();
        assert_eq!(
            left,
            [format!("{prefix}own:{{{person}}}:e")],
            "round {round}: only the epoch of the forget is left"
        );
    }
}

#[tokio::test]
async fn what_is_stored_holds_no_key_and_an_unreadable_entry_is_a_store_error() {
    let Some((dir, store, prefix)) = connect().await else {
        return;
    };
    assert!(check(&dir, "a", OwnProvider::Openai, &entry(1)).await);
    let mut all = redis::cmd("HGETALL");
    all.arg(format!("{prefix}own:{{a}}:k:openai"));
    let rows: Vec<(String, String)> = store.command(&all).await.unwrap();
    let mut members: Vec<_> = rows.iter().map(|(k, _)| k.clone()).collect();
    members.sort();
    assert_eq!(
        members,
        ["cap", "gen", "models", "state", "vault_id", "version"],
        "the directory has no member that could hold a key"
    );
    // An entry that does not parse is never "no key" and never "no cap".
    let mut set = redis::cmd("HSET");
    set.arg(format!("{prefix}own:{{a}}:k:openai"))
        .arg("state")
        .arg("garbage");
    store.command::<u64>(&set).await.unwrap();
    assert!(dir.get("a", OwnProvider::Openai).await.is_err());
    assert!(dir.get_stamped("a", OwnProvider::Openai).await.is_err());
    assert!(dir.all("a").await.is_err());
}

/// A server that stops answering is an error on every read, never an empty answer: no key, no cap, no list. It runs a server of
/// its own, so the other tests keep theirs.
#[tokio::test]
async fn a_failed_read_is_never_no_key() {
    let Ok(mut server) = std::process::Command::new("redis-server")
        .args(["--port", "6398", "--save", "", "--appendonly", "no"])
        .stdout(std::process::Stdio::null())
        .spawn()
    else {
        assert!(
            std::env::var("ANOTHER_TEST_REQUIRE_REDIS").is_err(),
            "redis-server is not installed"
        );
        eprintln!("skipped: redis-server is not installed");
        return;
    };
    let mut connected = None;
    for _ in 0..50 {
        if let Ok(store) = RedisStore::connect(
            "redis://127.0.0.1:6398/",
            "gone:",
            Duration::from_millis(300),
            None,
            false,
        )
        .await
        {
            connected = Some(store);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let store = Arc::new(connected.expect("the server started"));
    let dir = RedisDirectory::new(store, "gone:");
    assert!(check(&dir, "a", OwnProvider::Openai, &entry(1)).await);
    assert!(dir.get("a", OwnProvider::Openai).await.unwrap().is_some());
    server.kill().unwrap();
    server.wait().unwrap();
    assert!(
        dir.get("a", OwnProvider::Openai).await.is_err(),
        "not `None`"
    );
    assert!(dir.get_stamped("a", OwnProvider::Openai).await.is_err());
    assert!(dir.all("a").await.is_err());
    assert!(
        dir.set_cap("a", OwnProvider::Openai, None).await.is_err(),
        "not `false`"
    );
    assert!(
        dir.day_tokens("a", OwnProvider::Openai, "20261222")
            .await
            .is_err()
    );
    assert!(dir.served("a", "2026-12").await.is_err());
    assert!(dir.remove_person("a").await.is_err());
}

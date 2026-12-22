//! The call path's writes in Redis: each is one script, so it cannot overwrite a cap, a state or a `forget`, a booking and the cap are one
//! step, and a call that ends after a `forget` writes nothing back. Needs `ANOTHER_TEST_REDIS_URL` (skipped without; fails when
//! `ANOTHER_TEST_REQUIRE_REDIS` is set, as CI sets it).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use adam_gateway::own_keys::OwnProvider;
use adam_gateway::own_keys::call::{DirectoryMeter, OwnMeter};
use adam_gateway::own_keys::directory::{
    DirEntry, KeyState, OwnKeyDirectory, RedisDirectory, Reserve,
};

/// Store an entry the way a passed check does.
async fn put(dir: &RedisDirectory, person: &str, entry: &DirEntry) {
    let (_, stamp) = dir.get_stamped(person, OwnProvider::Openai).await.unwrap();
    assert!(
        dir.put_checked(person, OwnProvider::Openai, &stamp, entry)
            .await
            .unwrap()
    );
}
use adam_gateway::own_keys::name::OwnModel;
use adam_gateway::redis_store::RedisStore;

/// A prefix no other test of any process shares: the process, a count that no two tests of this process share, and the time.
fn prefix() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        "gwtest-owncalls-{}-{}-{}:",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

async fn connect() -> Option<(Arc<RedisDirectory>, DirectoryMeter)> {
    let url = std::env::var("ANOTHER_TEST_REDIS_URL")
        .unwrap_or_else(|_| "redis://127.0.0.1:6379/".into());
    let prefix = prefix();
    match RedisStore::connect(&url, &prefix, Duration::from_millis(500), None, false).await {
        Ok(store) => {
            let dir = Arc::new(RedisDirectory::new(Arc::new(store), &prefix));
            Some((dir.clone(), DirectoryMeter::new(dir)))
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

const DAY: &str = "20261222";

#[tokio::test]
async fn a_booking_and_the_cap_are_one_step_and_the_correction_never_goes_below_zero() {
    let Some((dir, meter)) = connect().await else {
        return;
    };
    put(&dir, "a", &entry(3, Some(10))).await;
    // Forty bookings of one token race for a cap of ten: exactly ten are booked.
    let meter = Arc::new(meter);
    let mut tasks = Vec::new();
    for _ in 0..40 {
        let meter = Arc::clone(&meter);
        tasks.push(tokio::spawn(async move {
            meter
                .reserve("a", OwnProvider::Openai, DAY, 1, Some(10))
                .await
                .unwrap()
        }));
    }
    let mut booked = 0;
    for task in tasks {
        if task.await.unwrap() == Reserve::Booked {
            booked += 1;
        }
    }
    assert_eq!(booked, 10);
    assert_eq!(
        meter
            .day_tokens("a", OwnProvider::Openai, DAY)
            .await
            .unwrap(),
        10
    );
    // A correction down, past zero, stops at zero; one up goes up.
    meter
        .adjust("a", OwnProvider::Openai, DAY, -25)
        .await
        .unwrap();
    assert_eq!(
        meter
            .day_tokens("a", OwnProvider::Openai, DAY)
            .await
            .unwrap(),
        0
    );
    meter
        .adjust("a", OwnProvider::Openai, DAY, 7)
        .await
        .unwrap();
    assert_eq!(
        dir.day_tokens("a", OwnProvider::Openai, DAY).await.unwrap(),
        7
    );
    // The month's meter takes only what the provider counted, and last use moves forward only.
    meter
        .served("a", OwnProvider::Openai, "own.openai.gpt-4.1", "2026-12", 9)
        .await
        .unwrap();
    meter.touch("a", OwnProvider::Openai, 100).await.unwrap();
    meter.touch("a", OwnProvider::Openai, 50).await.unwrap();
    assert_eq!(
        dir.served("a", "2026-12").await.unwrap()["own.openai.gpt-4.1"],
        9
    );
    assert_eq!(
        dir.day_tokens("a", OwnProvider::Openai, DAY).await.unwrap(),
        7
    );
    let held = dir.get("a", OwnProvider::Openai).await.unwrap().unwrap();
    assert_eq!(held.last_used_at, Some(100));
    // What the writes did not touch: the cap, the version, the state, the models.
    assert_eq!(
        (held.cap, held.version, held.state),
        (Some(10), 3, KeyState::Ready)
    );
    assert_eq!(held.models, entry(3, None).models);
}

#[tokio::test]
async fn a_write_after_a_forget_brings_nothing_back() {
    let Some((dir, meter)) = connect().await else {
        return;
    };
    put(&dir, "a", &entry(1, None)).await;
    dir.remove("a", OwnProvider::Openai).await.unwrap();
    assert_eq!(
        meter
            .reserve("a", OwnProvider::Openai, DAY, 5, None)
            .await
            .unwrap(),
        Reserve::NoKey
    );
    meter
        .adjust("a", OwnProvider::Openai, DAY, 5)
        .await
        .unwrap();
    meter
        .served("a", OwnProvider::Openai, "own.openai.gpt-4.1", "2026-12", 5)
        .await
        .unwrap();
    meter.touch("a", OwnProvider::Openai, 100).await.unwrap();
    assert_eq!(
        dir.day_tokens("a", OwnProvider::Openai, DAY).await.unwrap(),
        0
    );
    assert!(dir.served("a", "2026-12").await.unwrap().is_empty());
    assert!(dir.get("a", OwnProvider::Openai).await.unwrap().is_none());
    // And after forget all, the month's meter is not made again.
    put(&dir, "a", &entry(1, None)).await;
    dir.remove_person("a").await.unwrap();
    meter
        .served("a", OwnProvider::Openai, "own.openai.gpt-4.1", "2026-12", 5)
        .await
        .unwrap();
    assert!(dir.served("a", "2026-12").await.unwrap().is_empty());
}

#[tokio::test]
async fn a_refusal_of_an_old_version_leaves_a_newer_key_ready() {
    let Some((dir, meter)) = connect().await else {
        return;
    };
    put(&dir, "a", &entry(2, None)).await;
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
    assert_eq!(held.models, entry(2, None).models);
}

/// A check that lands between the read of a refusal and its write: the old order of two steps, made to happen on purpose. The late
/// refusal names the version it is about, so it changes nothing.
#[tokio::test]
async fn a_check_that_lands_between_the_read_and_the_write_is_not_refused() {
    let Some((dir, meter)) = connect().await else {
        return;
    };
    put(&dir, "a", &entry(1, None)).await;
    // The call read version 1 and got its 401 ...
    let read = dir.get("a", OwnProvider::Openai).await.unwrap().unwrap();
    assert_eq!(read.version, 1);
    // ... and a check lands: version 2 serves ...
    put(&dir, "a", &entry(2, None)).await;
    // ... and only then the late refusal is written.
    assert!(
        !meter
            .refuse("a", OwnProvider::Openai, read.version)
            .await
            .unwrap()
    );
    let held = dir.get("a", OwnProvider::Openai).await.unwrap().unwrap();
    assert_eq!((held.version, held.state), (2, KeyState::Ready));
}

/// The same, a few hundred times and at once: whatever the order of a refusal of version 1 and a check that installs version 2, the
/// key that ends at version 2 is ready.
#[tokio::test]
async fn a_refusal_and_a_check_in_any_order_never_leave_a_newer_key_refused() {
    let Some((dir, meter)) = connect().await else {
        return;
    };
    let meter = Arc::new(meter);
    for round in 0..200 {
        let person = format!("p{round}");
        put(&dir, &person, &entry(1, None)).await;
        let refusing = {
            let (meter, person) = (Arc::clone(&meter), person.clone());
            tokio::spawn(
                async move { meter.refuse(&person, OwnProvider::Openai, 1).await.unwrap() },
            )
        };
        let checking = {
            let (dir, person) = (Arc::clone(&dir), person.clone());
            tokio::spawn(async move {
                let (_, stamp) = dir.get_stamped(&person, OwnProvider::Openai).await.unwrap();
                dir.put_checked(&person, OwnProvider::Openai, &stamp, &entry(2, None))
                    .await
                    .unwrap()
            })
        };
        let (_, installed) = (refusing.await.unwrap(), checking.await.unwrap());
        let held = dir
            .get(&person, OwnProvider::Openai)
            .await
            .unwrap()
            .unwrap();
        if installed {
            assert_eq!(held.version, 2);
            assert_eq!(
                held.state,
                KeyState::Ready,
                "round {round}: a late refusal of version 1 refused version 2"
            );
        }
    }
}

/// A forget leaves nothing of the call path behind: no booking, no counter, no meter, no use.
#[tokio::test]
async fn a_forget_leaves_nothing_of_the_call_path() {
    let Some((dir, meter)) = connect().await else {
        return;
    };
    for provider in [OwnProvider::Openai] {
        put(&dir, "a", &entry(1, Some(100))).await;
        meter
            .reserve("a", provider, DAY, 7, Some(100))
            .await
            .unwrap();
        meter.adjust("a", provider, DAY, -2).await.unwrap();
        meter
            .served("a", provider, "own.openai.gpt-4.1", "2026-12", 5)
            .await
            .unwrap();
        meter.touch("a", provider, 100).await.unwrap();
    }
    dir.remove_person("a").await.unwrap();
    assert!(dir.get("a", OwnProvider::Openai).await.unwrap().is_none());
    assert_eq!(
        dir.day_tokens("a", OwnProvider::Openai, DAY).await.unwrap(),
        0
    );
    assert!(dir.served("a", "2026-12").await.unwrap().is_empty());
}

//! The call path's writes in Redis: each is one script, so it cannot overwrite a cap, a state or a `forget`, a booking and the cap are one
//! step, and a call that ends after a `forget` writes nothing back. Needs `ANOTHER_TEST_REDIS_URL` (skipped without; fails when
//! `ANOTHER_TEST_REQUIRE_REDIS` is set, as CI sets it).
//!
//! The set-up and the reads of these tests wait for a slow store (`ev!`): a Redis that answers late on a loaded machine is a slow test,
//! not a wrong one. The timeout of the product's own client is not changed.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use adam_gateway::own_keys::OwnProvider;
use adam_gateway::own_keys::call::{DirectoryMeter, OwnMeter};
use adam_gateway::own_keys::directory::{
    DirEntry, KeyState, OwnKeyDirectory, RedisDirectory, Reserve,
};
use adam_gateway::own_keys::name::OwnModel;
use adam_gateway::redis_store::RedisStore;

/// Run a store call again while the store does not answer (a slow Redis), up to about ten seconds.
macro_rules! ev {
    ($call:expr) => {{
        let mut tries = 0;
        loop {
            match $call.await {
                Ok(value) => break value,
                Err(_) if tries < 50 => {
                    tries += 1;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Err(error) => panic!("the store did not answer in time: {error:?}"),
            }
        }
    }};
}

/// The id of the counter a booking is on.
fn cid_of(booked: Reserve) -> String {
    match booked {
        Reserve::Booked(cid) => cid,
        other => panic!("not booked: {other:?}"),
    }
}

/// Store an entry the way a passed check does, and give back the id the directory wrote.
async fn put(dir: &RedisDirectory, person: &str, entry: &DirEntry) -> String {
    for _ in 0..50 {
        let (_, stamp) = ev!(dir.get_stamped(person, OwnProvider::Openai));
        if ev!(dir.put_checked(person, OwnProvider::Openai, &stamp, entry)) {
            return ev!(dir.get(person, OwnProvider::Openai)).unwrap().eid;
        }
    }
    panic!("the entry could not be stored");
}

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
        eid: String::new(),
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
    let eid = put(&dir, "a", &entry(3, Some(10))).await;
    // Forty bookings of one token race for a cap of ten that the entry holds: exactly ten are booked.
    let meter = Arc::new(meter);
    let mut tasks = Vec::new();
    for _ in 0..40 {
        let (meter, eid) = (Arc::clone(&meter), eid.clone());
        tasks.push(tokio::spawn(async move {
            ev!(meter.reserve("a", OwnProvider::Openai, DAY, 1, &eid))
        }));
    }
    let mut booked = 0;
    let mut cids = std::collections::BTreeSet::new();
    for task in tasks {
        if let Reserve::Booked(cid) = task.await.unwrap() {
            booked += 1;
            cids.insert(cid);
        }
    }
    assert_eq!(booked, 10);
    assert_eq!(cids.len(), 1, "one counter, one id: {cids:?}");
    let cid = cids.into_iter().next().unwrap();
    assert_eq!(ev!(meter.day_tokens("a", OwnProvider::Openai, DAY)), 10);
    // A correction down, past zero, stops at zero; one up goes up.
    ev!(meter.adjust("a", OwnProvider::Openai, DAY, -25, &cid));
    assert_eq!(ev!(meter.day_tokens("a", OwnProvider::Openai, DAY)), 0);
    ev!(meter.adjust("a", OwnProvider::Openai, DAY, 7, &cid));
    assert_eq!(ev!(dir.day_tokens("a", OwnProvider::Openai, DAY)), 7);
    // The month's meter takes only what the provider counted, and last use moves forward only.
    ev!(meter.served(
        "a",
        OwnProvider::Openai,
        "own.openai.gpt-4.1",
        "2026-12",
        9,
        &cid
    ));
    ev!(meter.touch("a", OwnProvider::Openai, 100));
    ev!(meter.touch("a", OwnProvider::Openai, 50));
    assert_eq!(ev!(dir.served("a", "2026-12"))["own.openai.gpt-4.1"], 9);
    assert_eq!(ev!(dir.day_tokens("a", OwnProvider::Openai, DAY)), 7);
    let held = ev!(dir.get("a", OwnProvider::Openai)).unwrap();
    assert_eq!(held.last_used_at, Some(100));
    // What the writes did not touch: the cap, the version, the state, the models, the id.
    assert_eq!(
        (held.cap, held.version, held.state, held.eid.as_str()),
        (Some(10), 3, KeyState::Ready, eid.as_str())
    );
    assert_eq!(held.models, entry(3, None).models);
}

/// The cap that holds is the one the entry holds at the booking, not one the caller read earlier.
#[tokio::test]
async fn a_cap_lowered_after_the_caller_read_it_holds_at_the_booking() {
    let Some((dir, meter)) = connect().await else {
        return;
    };
    let eid = put(&dir, "a", &entry(1, Some(1000))).await;
    ev!(meter.reserve("a", OwnProvider::Openai, DAY, 100, &eid));
    ev!(dir.set_cap("a", OwnProvider::Openai, Some(50)));
    assert_eq!(
        ev!(meter.reserve("a", OwnProvider::Openai, DAY, 1, &eid)),
        Reserve::CapReached
    );
    ev!(dir.set_cap("a", OwnProvider::Openai, None));
    assert!(matches!(
        ev!(meter.reserve("a", OwnProvider::Openai, DAY, 1, &eid)),
        Reserve::Booked(_)
    ));
}

#[tokio::test]
async fn a_write_after_a_forget_brings_nothing_back() {
    let Some((dir, meter)) = connect().await else {
        return;
    };
    let eid = put(&dir, "a", &entry(1, None)).await;
    ev!(dir.remove("a", OwnProvider::Openai));
    assert_eq!(
        ev!(meter.reserve("a", OwnProvider::Openai, DAY, 5, &eid)),
        Reserve::NoKey
    );
    ev!(meter.adjust("a", OwnProvider::Openai, DAY, 5, "never-made"));
    ev!(meter.served(
        "a",
        OwnProvider::Openai,
        "own.openai.gpt-4.1",
        "2026-12",
        5,
        "never-made"
    ));
    ev!(meter.touch("a", OwnProvider::Openai, 100));
    assert_eq!(ev!(dir.day_tokens("a", OwnProvider::Openai, DAY)), 0);
    assert!(ev!(dir.served("a", "2026-12")).is_empty());
    assert!(ev!(dir.get("a", OwnProvider::Openai)).is_none());
    // And after forget all, the month's meter is not made again.
    let _eid = put(&dir, "a", &entry(1, None)).await;
    ev!(dir.remove_person("a"));
    ev!(meter.served(
        "a",
        OwnProvider::Openai,
        "own.openai.gpt-4.1",
        "2026-12",
        5,
        "never-made"
    ));
    assert!(ev!(dir.served("a", "2026-12")).is_empty());
}

/// A key forgotten and stored again at the very same version is another entry: the old call's late refusal does not refuse it. The
/// day's counter and the month's meter carry on across the forget, so the old call still counts.
#[tokio::test]
async fn a_key_stored_again_at_the_same_version_is_not_touched_by_the_old_ones_call() {
    let Some((dir, meter)) = connect().await else {
        return;
    };
    let old = put(&dir, "a", &entry(1, None)).await;
    let cid = cid_of(ev!(meter.reserve("a", OwnProvider::Openai, DAY, 3, &old)));
    ev!(dir.remove("a", OwnProvider::Openai));
    let new = put(&dir, "a", &entry(1, None)).await;
    assert_ne!(old, new);
    ev!(dir.add_tokens(
        "a",
        OwnProvider::Openai,
        "own.openai.gpt-4.1",
        DAY,
        "2026-12",
        3000
    ));
    // The old call's booking, correction, meter and late 401 name the entry they began with.
    assert_eq!(
        ev!(meter.reserve("a", OwnProvider::Openai, DAY, 1, &old)),
        Reserve::Replaced
    );
    ev!(meter.adjust("a", OwnProvider::Openai, DAY, 147, &cid));
    ev!(meter.served(
        "a",
        OwnProvider::Openai,
        "own.openai.gpt-4.1",
        "2026-12",
        150,
        &cid
    ));
    assert!(!ev!(meter.refuse("a", OwnProvider::Openai, &old, 1)));
    // The day's counter and the month's meter are the provider's, not the entry's: a forget keeps them, and the old call still counts.
    assert_eq!(ev!(dir.day_tokens("a", OwnProvider::Openai, DAY)), 3150);
    assert_eq!(ev!(dir.served("a", "2026-12"))["own.openai.gpt-4.1"], 3150);
    assert_eq!(
        ev!(dir.get("a", OwnProvider::Openai)).unwrap().state,
        KeyState::Ready
    );
    // The new entry's own refusal works.
    assert!(ev!(meter.refuse("a", OwnProvider::Openai, &new, 1)));
    assert_eq!(
        ev!(dir.get("a", OwnProvider::Openai)).unwrap().state,
        KeyState::Refused
    );
}

/// A late refusal of version 1 after a check stored version 2 of the same key entry: the entry is the same, the version is not, so
/// nothing changes. The late refusal comes after the check, which is the order that a read followed by a write could not tell apart.
#[tokio::test]
async fn a_late_refusal_after_a_check_leaves_the_newer_key_ready() {
    let Some((dir, meter)) = connect().await else {
        return;
    };
    let first = put(&dir, "a", &entry(1, None)).await;
    // A check lands: version 2 serves, and the entry keeps its id.
    let second = put(&dir, "a", &entry(2, None)).await;
    assert_eq!(first, second, "a check keeps the entry's id");
    assert!(!ev!(meter.refuse("a", OwnProvider::Openai, &first, 1)));
    let held = ev!(dir.get("a", OwnProvider::Openai)).unwrap();
    assert_eq!((held.version, held.state), (2, KeyState::Ready));
    assert!(ev!(meter.refuse("a", OwnProvider::Openai, &second, 2)));
    let held = ev!(dir.get("a", OwnProvider::Openai)).unwrap();
    assert_eq!(held.state, KeyState::Refused);
    assert_eq!(held.models, entry(2, None).models);
    // A forget ends the id; the next entry has a new one.
    ev!(dir.remove("a", OwnProvider::Openai));
    let third = put(&dir, "a", &entry(2, None)).await;
    assert_ne!(first, third);
}

/// A call that began on the old key still counts after a check replaced the key by a new version: the corrections name the entry only.
#[tokio::test]
async fn a_call_that_began_on_the_old_key_still_counts_after_a_replacement() {
    let Some((dir, meter)) = connect().await else {
        return;
    };
    let eid = put(&dir, "a", &entry(1, None)).await;
    let cid = cid_of(ev!(meter.reserve("a", OwnProvider::Openai, DAY, 3, &eid)));
    put(&dir, "a", &entry(2, None)).await;
    ev!(meter.adjust("a", OwnProvider::Openai, DAY, 147, &cid));
    ev!(meter.served(
        "a",
        OwnProvider::Openai,
        "own.openai.gpt-4.1",
        "2026-12",
        150,
        &cid
    ));
    assert_eq!(ev!(dir.day_tokens("a", OwnProvider::Openai, DAY)), 150);
    assert_eq!(ev!(dir.served("a", "2026-12"))["own.openai.gpt-4.1"], 150);
}

/// A forget leaves nothing of the call path behind: no booking, no counter, no meter, no use.
#[tokio::test]
async fn a_forget_leaves_nothing_of_the_call_path() {
    let Some((dir, meter)) = connect().await else {
        return;
    };
    let provider = OwnProvider::Openai;
    let eid = put(&dir, "a", &entry(1, Some(100))).await;
    let cid = cid_of(ev!(meter.reserve("a", provider, DAY, 7, &eid)));
    ev!(meter.adjust("a", provider, DAY, -2, &cid));
    ev!(meter.served("a", provider, "own.openai.gpt-4.1", "2026-12", 5, &cid));
    ev!(meter.touch("a", provider, 100));
    ev!(dir.remove_person("a"));
    assert!(ev!(dir.get("a", OwnProvider::Openai)).is_none());
    assert_eq!(ev!(dir.day_tokens("a", OwnProvider::Openai, DAY)), 0);
    assert!(ev!(dir.served("a", "2026-12")).is_empty());
}

/// A forget of one provider keeps the day's counter and the month's meter: a call that ends after it still corrects its booking and
/// still counts as served. Only forget-all deletes them, and after it nothing of a running call is written back.
#[tokio::test]
async fn a_forget_of_one_provider_keeps_the_counters_and_forget_all_deletes_them() {
    let Some((dir, meter)) = connect().await else {
        return;
    };
    let p = OwnProvider::Openai;
    let eid = put(&dir, "a", &entry(1, Some(500))).await;
    let cid = cid_of(ev!(meter.reserve("a", p, DAY, 100, &eid)));
    ev!(dir.remove("a", p));
    assert_eq!(
        ev!(dir.day_tokens("a", p, DAY)),
        100,
        "the forget kept the counter"
    );
    // The call that ends after the forget.
    ev!(meter.adjust("a", p, DAY, 50, &cid));
    ev!(meter.served("a", p, "own.openai.gpt-4.1", "2026-12", 150, &cid));
    assert_eq!(ev!(dir.day_tokens("a", p, DAY)), 150);
    assert_eq!(ev!(dir.served("a", "2026-12"))["own.openai.gpt-4.1"], 150);
    // The same key checked again, with the same cap, finds the counter where it was.
    let again = put(&dir, "a", &entry(1, Some(500))).await;
    assert_ne!(eid, again);
    assert_eq!(ev!(dir.day_tokens("a", p, DAY)), 150);
    // Forget all deletes the counters and the meter, and a late call brings none back.
    ev!(dir.remove_person("a"));
    assert_eq!(ev!(dir.day_tokens("a", p, DAY)), 0);
    assert!(ev!(dir.served("a", "2026-12")).is_empty());
    ev!(meter.adjust("a", p, DAY, 50, &cid));
    ev!(meter.served("a", p, "own.openai.gpt-4.1", "2026-12", 150, &cid));
    assert_eq!(ev!(dir.day_tokens("a", p, DAY)), 0);
    assert!(ev!(dir.served("a", "2026-12")).is_empty());
}

/// A correction names the counter its booking was on. Book 5,000, forget all, add the key again, book 900: the old call's correction
/// (-4,900) and its `served` find another counter and change nothing.
#[tokio::test]
async fn a_correction_of_an_erased_counter_does_not_touch_the_counter_that_came_after() {
    let Some((dir, meter)) = connect().await else {
        return;
    };
    let p = OwnProvider::Openai;
    let old = put(&dir, "a", &entry(1, None)).await;
    let old_cid = cid_of(ev!(meter.reserve("a", p, DAY, 5000, &old)));
    ev!(dir.remove_person("a"));
    let new = put(&dir, "a", &entry(1, None)).await;
    let new_cid = cid_of(ev!(meter.reserve("a", p, DAY, 900, &new)));
    assert_ne!(old_cid, new_cid, "forget-all ends the counter's id");
    ev!(meter.adjust("a", p, DAY, -4900, &old_cid));
    ev!(meter.served("a", p, "own.openai.gpt-4.1", "2026-12", 100, &old_cid));
    assert_eq!(ev!(dir.day_tokens("a", p, DAY)), 900);
    assert!(ev!(dir.served("a", "2026-12")).is_empty());
    // The new call's own correction works.
    ev!(meter.adjust("a", p, DAY, -300, &new_cid));
    assert_eq!(ev!(dir.day_tokens("a", p, DAY)), 600);
}

/// A forget of one provider keeps the counter and its id: the same counter is booked on after a key is added again.
#[tokio::test]
async fn a_forget_of_one_provider_keeps_the_counters_id() {
    let Some((dir, meter)) = connect().await else {
        return;
    };
    let p = OwnProvider::Openai;
    let old = put(&dir, "a", &entry(1, None)).await;
    let first = cid_of(ev!(meter.reserve("a", p, DAY, 10, &old)));
    ev!(dir.remove("a", p));
    let new = put(&dir, "a", &entry(1, None)).await;
    let second = cid_of(ev!(meter.reserve("a", p, DAY, 10, &new)));
    assert_eq!(first, second);
    assert_eq!(ev!(dir.day_tokens("a", p, DAY)), 20);
}

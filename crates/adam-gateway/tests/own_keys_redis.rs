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
        eid: String::new(),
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
    dir.put_checked(person, provider, &stamp, entry)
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
    // The directory writes an id of its own at each check.
    let mut got = dir.get("a", OwnProvider::Openai).await.unwrap().unwrap();
    assert!(!got.eid.is_empty());
    got.eid = String::new();
    assert_eq!(got, entry(2));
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
        dir.set_state("a", OwnProvider::Openai, 2, KeyState::Refused)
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
    assert!(!dir.put_checked("a", p, &stamp, &checked).await.unwrap());
    let held = dir.get("a", p).await.unwrap().unwrap();
    assert_eq!((held.version, held.cap), (1, Some(5)));

    // A refusal of the key during the check.
    let (_, stamp) = dir.get_stamped("a", p).await.unwrap();
    assert!(dir.set_state("a", p, 1, KeyState::Refused).await.unwrap());
    assert!(!dir.put_checked("a", p, &stamp, &checked).await.unwrap());
    assert_eq!(
        dir.get("a", p).await.unwrap().unwrap().state,
        KeyState::Refused
    );

    // A forget during the check of an entry that exists.
    let (_, stamp) = dir.get_stamped("a", p).await.unwrap();
    dir.remove("a", p).await.unwrap();
    assert!(!dir.put_checked("a", p, &stamp, &checked).await.unwrap());
    assert!(dir.get("a", p).await.unwrap().is_none(), "a forget wins");

    // A forget during the first check, when there was no entry to change.
    let (none, stamp) = dir.get_stamped("a", p).await.unwrap();
    assert!(none.is_none());
    dir.remove("a", p).await.unwrap();
    assert!(!dir.put_checked("a", p, &stamp, &checked).await.unwrap());
    assert!(dir.get("a", p).await.unwrap().is_none());

    // Account deletion during a check, of a person that held other keys, and of one that held none.
    assert!(check(&dir, "a", OwnProvider::Mistral, &entry(1)).await);
    let (_, stamp) = dir.get_stamped("a", p).await.unwrap();
    dir.remove_person("a").await.unwrap();
    assert!(!dir.put_checked("a", p, &stamp, &checked).await.unwrap());
    assert!(dir.all("a").await.unwrap().is_empty(), "nothing came back");
    let (_, stamp) = dir.get_stamped("nobody", p).await.unwrap();
    dir.remove_person("nobody").await.unwrap();
    assert!(
        !dir.put_checked("nobody", p, &stamp, &checked)
            .await
            .unwrap()
    );

    // Another check that stored first: the second from the same stamp stores nothing.
    let (_, first) = dir.get_stamped("c", p).await.unwrap();
    let (_, second) = dir.get_stamped("c", p).await.unwrap();
    assert!(dir.put_checked("c", p, &first, &entry(1)).await.unwrap());
    assert!(!dir.put_checked("c", p, &second, &entry(2)).await.unwrap());
    assert_eq!(dir.get("c", p).await.unwrap().unwrap().version, 1);

    // A use during the check changes nothing the check read, and the last use is kept across it.
    let (_, stamp) = dir.get_stamped("c", p).await.unwrap();
    dir.touch("c", p, 77).await.unwrap();
    assert!(dir.put_checked("c", p, &stamp, &entry(3)).await.unwrap());
    let held = dir.get("c", p).await.unwrap().unwrap();
    assert_eq!((held.version, held.last_used_at), (3, Some(77)));
}

/// A refusal names the vault version it is about: a late refusal of an old key never touches a newer one.
#[tokio::test]
async fn a_late_refusal_of_an_old_key_never_touches_a_newer_one() {
    let Some((dir, _store, _)) = connect().await else {
        return;
    };
    let p = OwnProvider::Openai;
    assert!(check(&dir, "a", p, &entry(1)).await);
    assert!(check(&dir, "a", p, &entry(2)).await);
    // The provider refused version 1, long after version 2 replaced it.
    assert!(!dir.set_state("a", p, 1, KeyState::Refused).await.unwrap());
    assert_eq!(
        dir.get("a", p).await.unwrap().unwrap().state,
        KeyState::Ready
    );
    // A refusal of the version that stands changes it, and so does nothing for a person with no key.
    assert!(dir.set_state("a", p, 2, KeyState::Refused).await.unwrap());
    assert_eq!(
        dir.get("a", p).await.unwrap().unwrap().state,
        KeyState::Refused
    );
    assert!(
        !dir.set_state("nobody", p, 1, KeyState::Refused)
            .await
            .unwrap()
    );
    // The memory directory keeps the same rule.
    let memory = adam_gateway::own_keys::directory::MemoryDirectory::new();
    memory.put("a", p, &entry(2)).await.unwrap();
    assert!(
        !memory
            .set_state("a", p, 1, KeyState::Refused)
            .await
            .unwrap()
    );
    assert!(
        memory
            .set_state("a", p, 2, KeyState::Refused)
            .await
            .unwrap()
    );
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

    // Forget of one provider drops its entry; its day counters stay, so that forgetting a key and checking it again does not restart the
    // cap (the rule before this follow-up dropped them with the entry; only forget-all drops them now). The month's meter stays.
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
    for (day, tokens) in [("20261221", 1), ("20261222", 18)] {
        assert_eq!(
            dir.day_tokens("a", OwnProvider::Openai, day).await.unwrap(),
            tokens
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
    for day in ["20261221", "20261222"] {
        assert_eq!(
            dir.day_tokens("a", OwnProvider::Openai, day).await.unwrap(),
            0,
            "forget all deletes the counters"
        );
    }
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
        [
            "cap", "eid", "gen", "models", "state", "vault_id", "version"
        ],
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

fn redis_url() -> String {
    std::env::var("ANOTHER_TEST_REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379/".into())
}

/// A TCP forwarder in front of the Redis of the tests, on a port the system picks. It can be stopped in the middle of a test
/// (the connections it accepted close, and new ones are refused), and it can answer `OOM` to the first write of a script, as a
/// Redis at its memory limit does, without any setting of the shared Redis being touched.
struct Forwarder {
    url: String,
    oom: Arc<std::sync::atomic::AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl Forwarder {
    async fn start() -> Self {
        let url = redis_url();
        let rest = url.strip_prefix("redis://").expect("a redis:// URL");
        let (authority, tail) = rest.split_once('/').unwrap_or((rest, ""));
        let (userinfo, target) = authority
            .rsplit_once('@')
            .map_or(("", authority), |(u, h)| (u, h));
        let target = target.to_owned();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = if userinfo.is_empty() {
            format!("redis://127.0.0.1:{port}/{tail}")
        } else {
            format!("redis://{userinfo}@127.0.0.1:{port}/{tail}")
        };
        let oom = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = oom.clone();
        let task = tokio::spawn(async move {
            // Dropping the set when the task is aborted aborts every connection too.
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let Ok((client, _)) = listener.accept().await else {
                    break;
                };
                let (target, flag) = (target.clone(), flag.clone());
                connections.spawn(async move {
                    let Ok(server) = tokio::net::TcpStream::connect(&target).await else {
                        return;
                    };
                    pipe(client, server, flag).await;
                });
            }
        });
        Self { url, oom, task }
    }

    fn fill_up(&self, full: bool) {
        self.oom.store(full, std::sync::atomic::Ordering::SeqCst);
    }

    /// Stop: the accepted connections close and the port refuses new ones.
    async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

/// Copy both ways. What the client sends is read as RESP commands, so a script can be changed on its way when the server is "full".
async fn pipe(
    mut client: tokio::net::TcpStream,
    mut server: tokio::net::TcpStream,
    full: Arc<std::sync::atomic::AtomicBool>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut from_client, mut to_client) = client.split();
    let (mut from_server, mut to_server) = server.split();
    let upstream = async {
        let mut pending: Vec<u8> = Vec::new();
        let mut chunk = vec![0_u8; 16 * 1024];
        loop {
            let Ok(n) = from_client.read(&mut chunk).await else {
                return;
            };
            if n == 0 {
                return;
            }
            pending.extend_from_slice(&chunk[..n]);
            while let Some((used, command)) = next_command(&pending) {
                let raw = pending[..used].to_vec();
                pending.drain(..used);
                let out = if full.load(std::sync::atomic::Ordering::SeqCst) {
                    refuse_first_write(&command).unwrap_or(raw)
                } else {
                    raw
                };
                if to_server.write_all(&out).await.is_err() {
                    return;
                }
            }
        }
    };
    let downstream = async {
        let _ = tokio::io::copy(&mut from_server, &mut to_client).await;
    };
    tokio::select! {
        () = upstream => {},
        () = downstream => {},
    }
}

/// One RESP command (an array of bulk strings) at the start of `buffer`: its length in bytes, and its arguments.
fn next_command(buffer: &[u8]) -> Option<(usize, Vec<Vec<u8>>)> {
    fn line(buffer: &[u8], at: usize) -> Option<(&[u8], usize)> {
        let end = buffer[at..].windows(2).position(|w| w == b"\r\n")?;
        Some((&buffer[at..at + end], at + end + 2))
    }
    let (head, mut at) = line(buffer, 0)?;
    let count: usize = std::str::from_utf8(head.strip_prefix(b"*")?)
        .ok()?
        .parse()
        .ok()?;
    let mut args = Vec::new();
    for _ in 0..count {
        let (size, next) = line(buffer, at)?;
        let size: usize = std::str::from_utf8(size.strip_prefix(b"$")?)
            .ok()?
            .parse()
            .ok()?;
        if buffer.len() < next + size + 2 {
            return None;
        }
        args.push(buffer[next..next + size].to_vec());
        at = next + size + 2;
    }
    Some((at, args))
}

/// What a Redis at its memory limit does to a script: the first command that may add memory is refused (`OOM`), and what the
/// script did before stays done. The script of an `EVAL` is changed on its way to say so at its first such line.
fn refuse_first_write(command: &[Vec<u8>]) -> Option<Vec<u8>> {
    if !command.first()?.eq_ignore_ascii_case(b"EVAL") {
        return None;
    }
    let script = String::from_utf8(command.get(1)?.clone()).ok()?;
    let writes = [
        "redis.call('INCR'",
        "redis.call('SET'",
        "redis.call('HSET'",
        "redis.call('HINCRBY'",
        "redis.call('SADD'",
    ];
    let changed: Vec<String> = {
        let mut done = false;
        script
            .lines()
            .map(|line| {
                if !done && writes.iter().any(|w| line.contains(w)) {
                    done = true;
                    "do return redis.error_reply('OOM command not allowed when used memory > maxmemory.') end".to_owned()
                } else {
                    line.to_owned()
                }
            })
            .collect()
    };
    let changed = changed.join("\n");
    let mut out = Vec::new();
    out.extend_from_slice(format!("*{}\r\n", command.len()).as_bytes());
    for (n, arg) in command.iter().enumerate() {
        let arg = if n == 1 {
            changed.as_bytes()
        } else {
            arg.as_slice()
        };
        out.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        out.extend_from_slice(arg);
        out.extend_from_slice(b"\r\n");
    }
    Some(out)
}

async fn through(forwarder: &Forwarder, prefix: &str) -> (RedisDirectory, Arc<RedisStore>) {
    let store = RedisStore::connect(
        &forwarder.url,
        prefix,
        Duration::from_millis(500),
        None,
        false,
    )
    .await
    .expect("the forwarder answers");
    let store = Arc::new(store);
    (RedisDirectory::new(store.clone(), prefix), store)
}

/// A server that stops answering is an error on every read, never an empty answer: no key, no cap, no list. The test stops its own
/// forwarder, so the shared Redis keeps serving the other tests.
#[tokio::test]
async fn a_failed_read_is_never_no_key() {
    let Some(_) = connect().await else {
        return;
    };
    let forwarder = Forwarder::start().await;
    let (dir, _store) = through(&forwarder, &prefix()).await;
    assert!(check(&dir, "a", OwnProvider::Openai, &entry(1)).await);
    assert!(dir.get("a", OwnProvider::Openai).await.unwrap().is_some());
    forwarder.stop().await;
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

/// The epoch expires (after a day) or is evicted, and a new forget starts it again: a check that read the epoch before must still
/// find it changed, or its write would bring the entry back.
#[tokio::test]
async fn a_forget_wins_also_when_the_epoch_has_expired() {
    let Some((dir, store, prefix)) = connect().await else {
        return;
    };
    let p = OwnProvider::Openai;
    assert!(check(&dir, "a", p, &entry(1)).await);
    dir.remove("a", p).await.unwrap();
    // A check reads the epoch, and the generation of an entry that is not there.
    let (none, stamp) = dir.get_stamped("a", p).await.unwrap();
    assert!(none.is_none());
    // The epoch key goes (it expired, or the server evicted it), and another forget comes in.
    let mut del = redis::cmd("DEL");
    del.arg(format!("{prefix}own:{{a}}:e"));
    let _: u64 = store.command(&del).await.unwrap();
    dir.remove("a", p).await.unwrap();
    assert!(
        !dir.put_checked("a", p, &stamp, &entry(2)).await.unwrap(),
        "the check's write must not undo the forget"
    );
    assert!(dir.get("a", p).await.unwrap().is_none());
    // The same for a forget of the whole person.
    let (_, stamp) = dir.get_stamped("a", p).await.unwrap();
    let _: u64 = store.command(&del).await.unwrap();
    dir.remove_person("a").await.unwrap();
    assert!(!dir.put_checked("a", p, &stamp, &entry(2)).await.unwrap());
    assert!(dir.all("a").await.unwrap().is_empty());
}

/// A Redis at its memory limit refuses a write that adds memory. A forget must still delete the entry: it deletes first, and writes
/// its epoch after, so a refused epoch leaves the entry gone and the caller repeating the forget.
#[tokio::test]
async fn a_forget_deletes_the_entry_also_on_a_full_redis() {
    let Some(_) = connect().await else {
        return;
    };
    let forwarder = Forwarder::start().await;
    let (dir, _store) = through(&forwarder, &prefix()).await;
    let p = OwnProvider::Openai;
    for person in ["a", "b"] {
        assert!(check(&dir, person, p, &entry(1)).await);
        assert!(check(&dir, person, OwnProvider::Mistral, &entry(1)).await);
        dir.add_tokens(person, p, "own.openai.gpt-4.1", "20261222", "2026-12", 5)
            .await
            .unwrap();
    }
    forwarder.fill_up(true);
    // The write of the epoch is refused; the forget says so and is repeated by its caller. What it deleted stays deleted.
    assert!(dir.remove("a", p).await.is_err());
    assert!(dir.remove_person("b").await.is_err());
    forwarder.fill_up(false);
    assert!(
        dir.get("a", p).await.unwrap().is_none(),
        "the entry is gone"
    );
    assert!(
        dir.get("a", OwnProvider::Mistral).await.unwrap().is_some(),
        "only that provider"
    );
    assert!(
        dir.all("b").await.unwrap().is_empty(),
        "the whole person is gone"
    );
    assert!(dir.served("b", "2026-12").await.unwrap().is_empty());
    // And a check that began before the refused forget cannot bring anything back once the forget is repeated.
    dir.remove("a", p).await.unwrap();
    dir.remove_person("b").await.unwrap();
    forwarder.stop().await;
}

/// The call path on a Redis that can be read and not written (at its memory limit): a booking is refused, so a call is never made on a
/// counter that cannot hold it, and what was booked before stays.
#[tokio::test]
async fn a_booking_on_a_full_redis_is_refused_and_a_read_still_answers() {
    use adam_gateway::own_keys::call::{DirectoryMeter, OwnMeter};
    let Some(_) = connect().await else {
        return;
    };
    let forwarder = Forwarder::start().await;
    let (dir, _store) = through(&forwarder, &prefix()).await;
    let p = OwnProvider::Openai;
    assert!(check(&dir, "a", p, &entry(1)).await);
    let eid = dir.get("a", p).await.unwrap().unwrap().eid;
    let meter = DirectoryMeter::new(Arc::new(dir));
    assert!(matches!(
        meter.reserve("a", p, "20261222", 4, &eid).await.unwrap(),
        adam_gateway::own_keys::directory::Reserve::Booked(_)
    ));
    forwarder.fill_up(true);
    assert!(meter.reserve("a", p, "20261222", 4, &eid).await.is_err());
    assert_eq!(
        meter.day_tokens("a", p, "20261222").await.unwrap(),
        4,
        "a read still answers"
    );
    forwarder.fill_up(false);
    forwarder.stop().await;
}

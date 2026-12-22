//! The service's rules: a lookup copies nothing it need not, a key is kept only for an entry that still stands, the vault and the
//! whole check have deadlines, a check whose caller has gone stores nothing, a provider's lists are read whole, and a key a provider
//! echoes in a list is not kept.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "own_common.rs"]
mod own_common;

use std::sync::Arc;
use std::time::Duration;

use adam_gateway::own_keys::OwnProvider;
use adam_gateway::own_keys::directory::{DirEntry, KeyState, OwnKeyDirectory};
use adam_gateway::own_keys::name::OwnModel;
use adam_gateway::own_keys::service::OwnKeyError;
use own_common::*;
use serde_json::json;

fn big_entry(provider: OwnProvider, models: usize) -> DirEntry {
    DirEntry {
        eid: String::new(),
        vault_id: VID.to_owned(),
        version: 1,
        models: (0..models)
            .map(|n| OwnModel {
                name: format!("own.{}.model-{n:04}", provider.id()),
                id: format!("vendor/model-{n:04}-with-a-long-exact-provider-id"),
                label: format!("Model number {n} with a label that is long enough to count"),
            })
            .collect(),
        state: KeyState::Ready,
        cap: None,
        last_used_at: None,
    }
}

/// 500 models on each of the 7 providers: a lookup reads the one provider the name carries, and a list shares one entry per
/// provider instead of copying it for every model.
#[tokio::test]
async fn a_lookup_reads_one_provider_and_copies_no_list() {
    let w = world().await;
    for provider in OwnProvider::ALL {
        w.dir
            .put("p", provider, &big_entry(provider, 500))
            .await
            .unwrap();
    }
    let before = w.dir.reads();
    let found = w
        .keys
        .resolve("p", "own.mistral.model-0499")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        found.model.id,
        "vendor/model-0499-with-a-long-exact-provider-id"
    );
    assert_eq!(w.dir.reads() - before, 1, "one entry read, not seven");
    // A name that carries no provider of the list reads nothing at all.
    let before = w.dir.reads();
    for name in [
        "own.acme.model-0001",
        "own.model",
        "own.",
        "gpt-4.1",
        "own..x",
    ] {
        assert!(w.keys.resolve("p", name).await.unwrap().is_none(), "{name}");
    }
    assert_eq!(w.dir.reads(), before);
    // The list: 3500 models, seven entries; every model of a provider shares its provider's entry.
    let all = w.keys.models_of("p").await.unwrap();
    // DeepInfra is off, so six providers are listed.
    assert_eq!(all.len(), 3000);
    for provider in OwnProvider::ALL.into_iter().filter(|p| p.verifiable()) {
        let mine: Vec<_> = all.iter().filter(|r| r.provider == provider).collect();
        assert_eq!(mine.len(), 500);
        assert!(
            mine.iter().all(|r| Arc::ptr_eq(&r.entry, &mine[0].entry)),
            "{provider:?}"
        );
    }
    let copies: usize = all
        .iter()
        .map(|r| Arc::strong_count(&r.entry))
        .max()
        .unwrap();
    assert!(copies <= 501, "one handle per model, one entry: {copies}");
}

/// A key read while the entry was forgotten, replaced or refused is not kept, and the call that asked for it finds no key.
#[tokio::test]
async fn a_key_is_kept_only_for_an_entry_that_still_stands() {
    let w = world().await;
    w.vault.put(VID, OwnProvider::Openai, 1, "k1").await;
    let held = DirEntry {
        eid: String::new(),
        vault_id: VID.to_owned(),
        version: 1,
        models: vec![],
        state: KeyState::Ready,
        cap: None,
        last_used_at: None,
    };
    // The entry is gone when the vault answers.
    assert!(
        w.keys
            .key_for("p", OwnProvider::Openai, &held)
            .await
            .is_err()
    );
    assert_eq!(w.keys.cache().len().await, 0);
    // Another vault id or version stands now.
    let mut other = held.clone();
    other.vault_id = "ffffffffffffffffffffffffffffffff".to_owned();
    w.dir.put("p", OwnProvider::Openai, &other).await.unwrap();
    assert!(
        w.keys
            .key_for("p", OwnProvider::Openai, &held)
            .await
            .is_err()
    );
    // The key was refused meanwhile.
    let mut refused = held.clone();
    refused.state = KeyState::Refused;
    w.dir.put("p", OwnProvider::Openai, &refused).await.unwrap();
    assert!(
        w.keys
            .key_for("p", OwnProvider::Openai, &held)
            .await
            .is_err()
    );
    assert_eq!(w.keys.cache().len().await, 0, "nothing was kept");
    // Versions restart at 1 after a delete: the key of an earlier life of the entry is never served for the new one.
    w.dir.put("p", OwnProvider::Openai, &held).await.unwrap();
    assert_eq!(
        w.keys
            .key_for("p", OwnProvider::Openai, &held)
            .await
            .unwrap()
            .expose(),
        "k1"
    );
    w.keys.forget("p", "openai").await.unwrap();
    let mut reborn = held.clone();
    reborn.vault_id = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_owned();
    w.dir.put("p", OwnProvider::Openai, &reborn).await.unwrap();
    w.vault
        .put(&reborn.vault_id, OwnProvider::Openai, 1, "k-new")
        .await;
    assert_eq!(
        w.keys
            .key_for("p", OwnProvider::Openai, &reborn)
            .await
            .unwrap()
            .expose(),
        "k-new"
    );
}

/// A forget that comes in while the vault is being read is not undone by the cache.
#[tokio::test(start_paused = true)]
async fn a_forget_during_the_vault_read_leaves_nothing_cached() {
    let w = world().await;
    w.vault.put(VID, OwnProvider::Openai, 1, "k1").await;
    w.vault.set_delay(Duration::from_secs(1));
    let held = DirEntry {
        eid: String::new(),
        vault_id: VID.to_owned(),
        version: 1,
        models: vec![],
        state: KeyState::Ready,
        cap: None,
        last_used_at: None,
    };
    w.dir.put("p", OwnProvider::Openai, &held).await.unwrap();
    let keys = w.keys.clone();
    let reading = tokio::spawn({
        let held = held.clone();
        async move {
            keys.key_for("p", OwnProvider::Openai, &held)
                .await
                .map(|_| ())
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    // The person forgets another key while the vault is read: the generation moves, and the read key is not kept.
    w.keys.forget("p", "mistral").await.unwrap();
    let _ = reading.await.unwrap();
    assert_eq!(w.keys.cache().len().await, 0);
}

/// All the vault work is bound by 3 s, and the whole check by 20 s.
#[tokio::test(start_paused = true)]
async fn the_vault_and_the_whole_check_have_deadlines() {
    let w = world_with(Duration::from_secs(60), Duration::from_secs(60)).await;
    w.vault.put(VID, OwnProvider::Openai, 1, "k").await;
    w.vault.set_delay(Duration::from_secs(60));
    let started = tokio::time::Instant::now();
    let answer = call(
        &w.router,
        "PUT",
        "/internal/own-keys/p/openai",
        Some(&json!({"vaultId": VID, "version": 1, "dailyTokens": null})),
        None,
    )
    .await;
    assert_eq!(answer.status, 503);
    assert_eq!(answer.body().unwrap()["class"], "vault_unavailable");
    assert!(
        started.elapsed() <= Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );

    // A provider that never answers: the check ends at 20 s, as `unreachable`, and stores nothing.
    w.vault.set_delay(Duration::ZERO);
    let mut slow = Script::ok(json!([{"id": "m"}]));
    slow.delay = Duration::from_secs(55);
    w.stub.say(slow).await;
    let started = tokio::time::Instant::now();
    let answer = call(
        &w.router,
        "PUT",
        "/internal/own-keys/p/openai",
        Some(&json!({"vaultId": VID, "version": 1, "dailyTokens": null})),
        None,
    )
    .await;
    assert_eq!(
        (
            answer.status,
            answer.body().unwrap()["class"].as_str().unwrap()
        ),
        (422, "unreachable")
    );
    assert!(
        started.elapsed() <= Duration::from_secs(21),
        "{:?}",
        started.elapsed()
    );
    assert!(w.dir.get("p", OwnProvider::Openai).await.unwrap().is_none());
}

/// A check whose caller has gone is dropped where it stands and stores nothing.
#[tokio::test(start_paused = true)]
async fn a_check_whose_caller_has_gone_stores_nothing() {
    let w = world_with(Duration::from_secs(60), Duration::from_secs(60)).await;
    w.vault.put(VID, OwnProvider::Openai, 1, "k").await;
    let mut slow = Script::ok(json!([{"id": "m"}]));
    slow.delay = Duration::from_secs(10);
    w.stub.say(slow).await;
    let check = w.keys.check("p", "openai", VID, 1, None);
    // The caller gives up after 2 s.
    assert!(
        tokio::time::timeout(Duration::from_secs(2), check)
            .await
            .is_err()
    );
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert!(
        w.dir.get("p", OwnProvider::Openai).await.unwrap().is_none(),
        "nothing was stored"
    );
    assert_eq!(w.keys.cache().len().await, 0);
}

/// A key that a provider echoes in a model's id or name is not kept, and not answered.
#[tokio::test]
async fn a_key_echoed_in_a_list_is_not_kept() {
    let w = world().await;
    let key = "sk-ECHOED-0123456789";
    w.vault.put(VID, OwnProvider::Openai, 1, key).await;
    w.stub
        .say(Script::ok(json!([
            {"id": "gpt-4.1", "name": format!("GPT with {key} in its name")},
            {"id": format!("model-{key}")},
            {"id": "gpt-4.1-mini", "display_name": "Mini"}
        ])))
        .await;
    let answer = call(
        &w.router,
        "PUT",
        "/internal/own-keys/p/openai",
        Some(&json!({"vaultId": VID, "version": 1, "dailyTokens": null})),
        None,
    )
    .await;
    assert_eq!(answer.status, 200);
    let text = String::from_utf8_lossy(&answer.raw).into_owned();
    assert!(!text.contains("ECHOED"), "{text}");
    let body = answer.body().unwrap();
    let names: Vec<_> = body["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names, ["gpt-4.1", "gpt-4.1-mini"]);
    assert!(!w.dir.dump("p").await.contains("ECHOED"));
}

/// Anthropic's list is asked with `limit=1000` and read to its last page; Together's bare array is read.
#[tokio::test]
async fn a_list_is_read_whole() {
    let w = world().await;
    w.vault.put(VID, OwnProvider::Anthropic, 1, "k").await;
    w.stub
        .queue
        .lock()
        .await
        .extend([
            Script::status(
                200,
                &json!({"data": [{"id": "claude-a", "display_name": "A"}], "has_more": true, "last_id": "claude-a"}).to_string(),
            ),
            Script::status(
                200,
                &json!({"data": [{"id": "claude-b"}], "has_more": false, "last_id": "claude-b"}).to_string(),
            ),
        ]);
    let answer = call(
        &w.router,
        "PUT",
        "/internal/own-keys/p/anthropic",
        Some(&json!({"vaultId": VID, "version": 1, "dailyTokens": null})),
        None,
    )
    .await;
    assert_eq!(answer.status, 200, "{:?}", answer.body());
    let ids: Vec<_> = answer.body().unwrap()["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids, ["claude-a", "claude-b"]);
    let seen = w.stub.seen.lock().await.clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].path, "/v1/models?limit=1000");
    assert_eq!(seen[1].path, "/v1/models?limit=1000&after_id=claude-a");
    assert_eq!(seen[0].api_key.as_deref(), Some("k"));

    // Together: the array itself.
    w.vault.put(VID, OwnProvider::Together, 1, "k").await;
    w.stub
        .say(Script::status(
            200,
            r#"[{"id":"meta/llama","display_name":"Llama"}]"#,
        ))
        .await;
    let answer = call(
        &w.router,
        "PUT",
        "/internal/own-keys/p/together",
        Some(&json!({"vaultId": VID, "version": 1, "dailyTokens": null})),
        None,
    )
    .await;
    assert_eq!(answer.status, 200);
    assert_eq!(answer.body().unwrap()["models"][0]["id"], "meta/llama");
}

/// OpenRouter's public list answers any string as a key: the check asks the user's own list.
#[tokio::test]
async fn openrouter_is_asked_for_the_users_own_list() {
    let w = world().await;
    w.vault.put(VID, OwnProvider::Openrouter, 1, "k").await;
    w.stub.say(Script::ok(json!([{"id": "a/b"}]))).await;
    let answer = call(
        &w.router,
        "PUT",
        "/internal/own-keys/p/openrouter",
        Some(&json!({"vaultId": VID, "version": 1, "dailyTokens": null})),
        None,
    )
    .await;
    assert_eq!(answer.status, 200);
    assert_eq!(w.stub.seen.lock().await[0].path, "/api/v1/models/user");
}

/// A provider that is switched off is off for a check, a cap and a status, and only a forget still reaches it.
#[tokio::test]
async fn a_provider_that_is_switched_off_is_off_for_stored_keys_too() {
    use adam_gateway::own_keys::OwnKeys;
    use adam_gateway::own_keys::checker::Checker;
    let w = world().await;
    let keys = OwnKeys::new(
        [OwnProvider::Anthropic],
        w.dir.clone(),
        w.vault.clone(),
        Checker::for_stub_servers_only(Default::default(), Duration::from_secs(1)).unwrap(),
        Duration::from_secs(60),
    );
    w.dir
        .put("p", OwnProvider::Openai, &big_entry(OwnProvider::Openai, 3))
        .await
        .unwrap();
    assert!(keys.models_of("p").await.unwrap().is_empty());
    assert!(
        keys.resolve("p", "own.openai.model-0001")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        keys.check("p", "openai", VID, 1, None).await.err(),
        Some(OwnKeyError::UnknownProvider)
    );
    assert_eq!(
        keys.set_cap("p", "openai", Some(5)).await.err(),
        Some(OwnKeyError::UnknownProvider)
    );
    // Status leaves the provider out: "no news" for the orchestrator, never `refused` (that is the provider's own refusal).
    assert!(keys.status("p").await.unwrap().is_empty());
    assert!(
        keys.key_for("p", OwnProvider::Openai, &big_entry(OwnProvider::Openai, 1))
            .await
            .is_err()
    );
    keys.forget("p", "openai").await.unwrap();
    assert!(w.dir.get("p", OwnProvider::Openai).await.unwrap().is_none());
}

/// DeepInfra's model list serves a key without the right scope as an anonymous caller, and no route that an inference key alone
/// opens is documented: a check could store a key that was never valid as `ready`. It stays off, whatever the file says.
#[tokio::test]
async fn deepinfra_is_off_because_its_check_cannot_tell_a_key_from_none() {
    use adam_gateway::own_keys::OwnKeys;
    use adam_gateway::own_keys::checker::Checker;
    let w = world().await;
    let keys = OwnKeys::new(
        [OwnProvider::Deepinfra, OwnProvider::Openai],
        w.dir.clone(),
        w.vault.clone(),
        Checker::for_stub_servers_only(
            OwnProvider::ALL
                .into_iter()
                .map(|p| (p, w.stub.base.clone()))
                .collect(),
            Duration::from_secs(1),
        )
        .unwrap(),
        Duration::from_secs(60),
    );
    w.vault
        .put(VID, OwnProvider::Deepinfra, 1, "not-a-real-key")
        .await;
    // The anonymous answer of a list: a 200 with models, whatever the key was.
    w.stub.say(Script::ok(json!([{"id": "meta/llama"}]))).await;
    assert_eq!(
        keys.check("p", "deepinfra", VID, 1, None).await.err(),
        Some(OwnKeyError::UnknownProvider)
    );
    assert!(
        w.dir
            .get("p", OwnProvider::Deepinfra)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(w.stub.hits(), 0, "the provider was never asked");
    assert!(!keys.serves(OwnProvider::Deepinfra));
    assert!(keys.serves(OwnProvider::Openai));
}

/// A forget clears the cache again after the directory's: a key that a call read between the two steps is not left behind.
#[tokio::test(start_paused = true)]
async fn a_key_cached_while_the_forget_was_running_is_cleared_when_it_ends() {
    let w = world().await;
    w.vault.put(VID, OwnProvider::Openai, 1, "k1").await;
    let held = big_entry(OwnProvider::Openai, 1);
    w.dir.put("p", OwnProvider::Openai, &held).await.unwrap();
    // The forget reaches the directory only after 5 s.
    w.dir.set_remove_delay(Duration::from_secs(5));
    let keys = w.keys.clone();
    let forgetting = tokio::spawn(async move { keys.forget("p", "openai").await });
    tokio::time::sleep(Duration::from_secs(1)).await;
    // A call reads the key now: the entry is still there, so the key is cached.
    w.keys
        .key_for("p", OwnProvider::Openai, &held)
        .await
        .unwrap();
    assert_eq!(w.keys.cache().len().await, 1);
    forgetting.await.unwrap().unwrap();
    assert!(w.dir.get("p", OwnProvider::Openai).await.unwrap().is_none());
    assert_eq!(w.keys.cache().len().await, 0, "the forget cleared it again");
}

/// A check whose caller closes the connection stores nothing, with a real connection: the handler is dropped where it stands, so
/// the write that would follow the provider's answer never happens.
#[tokio::test]
async fn a_check_whose_connection_was_closed_stores_nothing() {
    use tokio::io::AsyncWriteExt;
    let w = world_with(Duration::from_secs(30), Duration::from_secs(60)).await;
    w.vault.put(VID, OwnProvider::Openai, 1, "k").await;
    let mut slow = Script::ok(json!([{"id": "m"}]));
    slow.delay = Duration::from_secs(3);
    w.stub.say(slow).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = w.router.clone();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let body = cbor(&json!({"vaultId": VID, "version": 1, "dailyTokens": null}));
    let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
    let head = format!(
        "PUT /internal/own-keys/p/openai HTTP/1.1\r\nHost: x\r\nContent-Type: application/cbor\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    socket.write_all(&body).await.unwrap();
    // The provider has been asked, and has not answered yet.
    for _ in 0..50 {
        if w.stub.hits() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(w.stub.hits(), 1);
    // The caller goes away: the connection is closed, for real.
    socket.shutdown().await.unwrap();
    drop(socket);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(
        w.dir.get("p", OwnProvider::Openai).await.unwrap().is_none(),
        "the check kept running after its caller had gone, and stored"
    );
    assert_eq!(w.keys.cache().len().await, 0);
}

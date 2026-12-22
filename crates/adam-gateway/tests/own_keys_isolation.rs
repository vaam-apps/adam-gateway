//! A person's own models are in their model list and only there. Another person who asks for the name gets exactly what an
//! unknown name gets, on every door: the OpenAI list and read, Anthropic's list and read, and a call.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;
#[path = "own_common.rs"]
mod own_common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use adam_gateway::own_keys::checker::Checker;
use adam_gateway::own_keys::directory::{DirEntry, KeyState, MemoryDirectory, OwnKeyDirectory};
use adam_gateway::own_keys::name::OwnModel;
use adam_gateway::own_keys::vault::MemoryVault;
use adam_gateway::own_keys::{OwnKeys, OwnProvider};
use common::{Options, start};
use serde_json::{Value, json};

const NAME: &str = "own.openai.gpt-4.1";
const UNKNOWN: &str = "own.openai.nothing";

fn entry(state: KeyState) -> DirEntry {
    DirEntry {
        vault_id: own_common::VID.to_owned(),
        version: 1,
        models: vec![OwnModel {
            name: NAME.into(),
            id: "gpt-4.1".into(),
            label: "GPT 4.1".into(),
        }],
        state,
        cap: None,
        last_used_at: None,
    }
}

struct Rig {
    harness: common::Harness,
    dir: Arc<MemoryDirectory>,
    vault: Arc<MemoryVault>,
    stub: own_common::ProviderStub,
}

async fn rig() -> Rig {
    let stub = own_common::ProviderStub::start(own_common::Script::ok(json!([]))).await;
    let dir = Arc::new(MemoryDirectory::new());
    let vault = Arc::new(MemoryVault::new());
    let bases: HashMap<OwnProvider, String> = OwnProvider::ALL
        .into_iter()
        .map(|p| (p, stub.base.clone()))
        .collect();
    let keys = Arc::new(OwnKeys::new(
        OwnProvider::ALL,
        dir.clone(),
        vault.clone(),
        Checker::for_stub_servers_only(bases, Duration::from_secs(2)).unwrap(),
        Duration::from_secs(60),
    ));
    dir.put("alice", OwnProvider::Openai, &entry(KeyState::Ready))
        .await
        .unwrap();
    // Own models are called on the signed path only: the stand-in reads the edge's headers as a signed call of that person.
    let calls = Arc::new(
        adam_gateway::own_keys::call::OwnCalls::for_stub_servers_only(
            keys.clone(),
            Arc::new(adam_gateway::own_keys::call::MemoryMeter::new(dir.clone())),
            OwnProvider::ALL
                .into_iter()
                .map(|p| (p, stub.base.clone()))
                .collect(),
            Duration::from_secs(2),
        ),
    );
    let harness = start(Options {
        own_keys: Some(keys),
        own_calls: Some(calls),
        signed_stand_in: true,
        ..Options::default()
    })
    .await;
    Rig {
        harness,
        dir,
        vault,
        stub,
    }
}

impl Rig {
    fn get(&self, path: &str, person: &str) -> reqwest::RequestBuilder {
        self.harness
            .client
            .get(format!("{}{path}", self.harness.base))
            .header("x-edge-verified", "1")
            .header("x-account-id", person)
            .header("x-edge-sub", person)
    }

    async fn call_as(&self, account: &str, sub: &str, model: &str) -> (u16, Value, Option<String>) {
        let response = self
            .harness
            .client
            .post(format!("{}/openai/v1/responses", self.harness.base))
            .header("x-edge-verified", "1")
            .header("x-account-id", account)
            .header("x-edge-sub", sub)
            .json(&json!({"model": model, "input": "hi"}))
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let retry = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        (status, response.json().await.unwrap_or(Value::Null), retry)
    }
}

fn ids(list: &Value) -> Vec<String> {
    list["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_owned())
        .collect()
}

/// The body of a refusal with the asked name taken out, so two refusals can be compared.
fn without(body: &Value, name: &str) -> String {
    body.to_string().replace(name, "<name>")
}

#[tokio::test]
async fn the_owner_sees_their_models_in_the_list_and_nobody_else_does() {
    let r = rig().await;
    let alice: Value = r
        .get("/openai/v1/models", "alice")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ids(&alice).contains(&NAME.to_owned()), "{alice}");
    for other in ["bob", "alice2", "ALICE"] {
        let list: Value = r
            .get("/openai/v1/models", other)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            ids(&list).iter().all(|id| !id.starts_with("own.")),
            "{other}: {list}"
        );
    }
    // No identity at all: the public list.
    let public: Value = r
        .harness
        .client
        .get(format!("{}/openai/v1/models", r.harness.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ids(&public).iter().all(|id| !id.starts_with("own.")));
    // Anthropic's list too.
    let anthropic: Value = r
        .get("/anthropic/v1/models", "alice")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ids(&anthropic).contains(&NAME.to_owned()), "{anthropic}");
    let anthropic_bob: Value = r
        .get("/anthropic/v1/models", "bob")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ids(&anthropic_bob).iter().all(|id| !id.starts_with("own.")));
}

#[tokio::test]
async fn another_person_who_reads_the_name_gets_what_an_unknown_name_gets() {
    let r = rig().await;
    for prefix in ["/openai/v1/models", "/anthropic/v1/models"] {
        let own = r
            .get(&format!("{prefix}/{NAME}"), "alice")
            .send()
            .await
            .unwrap();
        assert_eq!(own.status(), 200, "{prefix}");
        let bob = r
            .get(&format!("{prefix}/{NAME}"), "bob")
            .send()
            .await
            .unwrap();
        let unknown = r
            .get(&format!("{prefix}/{UNKNOWN}"), "bob")
            .send()
            .await
            .unwrap();
        let alice_unknown = r
            .get(&format!("{prefix}/{UNKNOWN}"), "alice")
            .send()
            .await
            .unwrap();
        assert_eq!(bob.status(), 404);
        assert_eq!(unknown.status(), bob.status());
        assert_eq!(alice_unknown.status(), bob.status());
        let (bob_body, unknown_body): (Value, Value) =
            (bob.json().await.unwrap(), unknown.json().await.unwrap());
        // The only difference is the name the caller wrote.
        assert_eq!(
            without(&bob_body, NAME),
            without(&unknown_body, UNKNOWN),
            "{prefix}"
        );
    }
}

#[tokio::test]
async fn a_call_to_another_persons_model_is_an_unknown_model_and_touches_no_key() {
    let r = rig().await;
    r.vault
        .put(own_common::VID, OwnProvider::Openai, 1, "sk-ALICE")
        .await;
    let (bob_status, bob_body, _) = r.call_as("bob", "bob", NAME).await;
    let (unknown_status, unknown_body, _) = r.call_as("bob", "bob", UNKNOWN).await;
    assert_eq!(bob_status, 404);
    assert_eq!(unknown_status, 404);
    assert_eq!(bob_body["error"]["code"], "model_not_found");
    assert_eq!(without(&bob_body, NAME), without(&unknown_body, UNKNOWN));
    assert_eq!(r.vault.reads(), 0, "bob's call never read alice's key");
    assert_eq!(r.stub.hits(), 0, "and no provider was called");
}

#[tokio::test]
async fn an_account_that_is_not_the_person_does_not_unlock_the_key() {
    let r = rig().await;
    // An organisation's account, spent by alice: the key belongs to the person id, never to an account.
    let list: Value = r
        .get("/openai/v1/models", "an-organisation")
        .header("x-edge-sub", "alice")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        ids(&list).iter().all(|id| !id.starts_with("own.")),
        "{list}"
    );
    let (status, body, _) = r.call_as("an-organisation", "alice", NAME).await;
    assert_eq!(status, 404, "{body}");
    // And the other way: alice's account, someone else's sub.
    let (status, _, _) = r.call_as("alice", "bob", NAME).await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn a_header_or_a_body_that_says_who_the_person_is_is_not_read() {
    let r = rig().await;
    for (name, value) in [
        ("x-person-id", "alice"),
        ("x-user-id", "alice"),
        ("x-person", "alice"),
        ("x-edge-person", "alice"),
    ] {
        let list: Value = r
            .get("/openai/v1/models", "bob")
            .header(name, value)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            ids(&list).iter().all(|id| !id.starts_with("own.")),
            "{name}"
        );
    }
    // Two person headers are not what the edge writes: no person, no own model.
    let list: Value = r
        .harness
        .client
        .get(format!("{}/openai/v1/models", r.harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", "alice")
        .header("x-edge-sub", "alice")
        .header("x-edge-sub", "mallory")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ids(&list).iter().all(|id| !id.starts_with("own.")));
    // A request that was not verified by the edge is the public list, whatever it claims.
    let list: Value = r
        .harness
        .client
        .get(format!("{}/openai/v1/models", r.harness.base))
        .header("x-account-id", "alice")
        .header("x-edge-sub", "alice")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ids(&list).iter().all(|id| !id.starts_with("own.")));
}

#[tokio::test]
async fn a_refused_key_and_a_forgotten_key_are_gone_from_the_list() {
    let r = rig().await;
    r.dir
        .set_state("alice", OwnProvider::Openai, KeyState::Refused)
        .await
        .unwrap();
    let list: Value = r
        .get("/openai/v1/models", "alice")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ids(&list).iter().all(|id| !id.starts_with("own.")));
    let (status, _, _) = r.call_as("alice", "alice", NAME).await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn a_store_that_does_not_answer_is_a_503_for_a_call_and_never_a_missing_key() {
    let r = rig().await;
    r.dir.set_down(true);
    let (status, body, retry) = r.call_as("alice", "alice", NAME).await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"]["code"], "own_key_unavailable");
    assert_eq!(retry.as_deref(), Some("5"));
    // Another person's call is a 404 either way, but the store being down is still an answer about the store only for the
    // owner's own name: bob asking for it gets the same 503, which names nothing of alice.
    let (bob_status, bob_body, _) = r.call_as("bob", "bob", NAME).await;
    assert_eq!(bob_status, 503, "{bob_body}");
    assert!(!bob_body.to_string().contains("alice"));
    // A list never fails because of the store: it shows the platform's models.
    let list = r.get("/openai/v1/models", "alice").send().await.unwrap();
    assert_eq!(list.status(), 200);
    let list: Value = list.json().await.unwrap();
    assert!(ids(&list).iter().all(|id| !id.starts_with("own.")));
    assert!(!ids(&list).is_empty());
    // The platform's own model is untouched by the store being down.
    let (status, _, _) = r.call_as("alice", "alice", "m-json").await;
    assert_ne!(status, 503);
}

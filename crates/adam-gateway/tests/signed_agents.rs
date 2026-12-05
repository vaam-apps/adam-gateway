//! The signed-agent path (`identity.signedAgents`): a cloud agent's call, signed with its workload key and sent straight
//! to the gateway, is checked with the edge's verifier and billed to the person whose device signed the prompt envelope the
//! call carries (`Prompt-User-Signature` and `Prompt-Binding`). The records are in the verifier's in-memory store, and the
//! keys are made up for each test.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use adam_gateway::signed_agents::{SignedAgents, SignedAgentsSettings};
use adam_request_verify::cose::{Key, sha256};
use adam_request_verify::sign::{SignedBody, Signer, prompt_binding, seal};
use adam_request_verify::testkit::{FixedClock, MemoryStore};
use adam_request_verify::verify::{Limits, Verifier};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::{Harness, Options, start};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{Value, json};

const NOW: i64 = 1_900_000_000;
/// What `another-signer` signs for.
const AUDIENCE: &str = "gateway";
/// The API origin the person's device signs for.
const PROMPT_AUDIENCE: &str = "https://api.example.invalid";
const MAX_AGE: i64 = 86_400;
const PATH: &str = "/openai/v1/responses";
const PERSON: &str = "acc_person";
const THREAD: &str = "thread-0001";
const MESSAGE: &str = "msg-0001";

struct World {
    harness: Harness,
    store: Arc<MemoryStore>,
    idp: Ed25519KeyPair,
}

/// A person's prompt, as the orchestrator hands it to the agent: the two header values.
struct Prompt {
    envelope: String,
    binding: String,
}

impl World {
    /// A workload key of `kind`, sealed for `sub` in the store: the identity provider's record of a request key.
    async fn key(&self, sub: &str, kind: &str) -> Signer {
        self.workload(sub, "chat", kind).await
    }

    /// A workload key named `device` (the workload's name, which the binding's `agent` must be).
    async fn workload(&self, sub: &str, device: &str, kind: &str) -> Signer {
        let signer = Signer::generate(true);
        let record = signer.record(sub, device, kind, NOW - 100, NOW + 10_000);
        self.store
            .put(&signer.kid, &seal(&self.idp, &signer.kid, &record))
            .await;
        signer
    }

    /// A person's prompt key of `kind`, sealed as the identity provider seals a `prompt` certificate.
    async fn device(&self, kind: &str) -> Signer {
        let signer = Signer::generate(false);
        let record = signer.prompt_record(PERSON, "device-1", kind, NOW - 100, NOW + 10_000);
        self.store
            .put(&signer.kid, &seal(&self.idp, &signer.kid, &record))
            .await;
        signer
    }

    /// A call signed as another-signer signs one with a body: a single message up to 4096 bytes, a stream above.
    fn called(&self, signer: &Signer, body: &Value) -> reqwest::RequestBuilder {
        let data = serde_json::to_vec(body).unwrap();
        self.post_signed(
            PATH,
            &signer.signed_body("POST", PATH, "application/json", &data, NOW + 60),
        )
    }

    /// A signed body as it goes on the wire: its media type, and its `Stream-Header` when it has one.
    fn post_signed(&self, path: &str, signed: &SignedBody) -> reqwest::RequestBuilder {
        let request = self
            .harness
            .client
            .post(format!("{}{path}", self.harness.base))
            .header("content-type", &signed.content_type)
            .body(signed.body.clone());
        match &signed.header {
            Some(header) => request.header("stream-header", header),
            None => request,
        }
    }

    /// A call with a `Request-Signature` over a plain body.
    fn signed(&self, signer: &Signer, audience: &str, body: &Value) -> reqwest::RequestBuilder {
        let data = serde_json::to_vec(body).unwrap();
        let signature = signer.request_signature(audience, "POST", PATH, None, &data, NOW);
        self.harness
            .client
            .post(format!("{}{PATH}", self.harness.base))
            .header("request-signature", signature)
            .header("content-type", "application/json")
            .body(data)
    }
}

/// The binding of the test's message, and `p`.
fn binding_bytes() -> Vec<u8> {
    prompt_binding(
        "chat",
        &sha256(b"\"hello\""),
        MESSAGE,
        &sha256(b"{}"),
        THREAD,
    )
}

/// The person's honest prompt, signed at `iat`.
fn prompt(device: &Signer, iat: i64) -> Prompt {
    let binding = binding_bytes();
    Prompt {
        envelope: device.prompt_envelope(PROMPT_AUDIENCE, &sha256(&binding), iat),
        binding: URL_SAFE_NO_PAD.encode(binding),
    }
}

/// Add the prompt's two headers.
fn with(request: reqwest::RequestBuilder, prompt: &Prompt) -> reqwest::RequestBuilder {
    request
        .header("prompt-user-signature", &prompt.envelope)
        .header("prompt-binding", &prompt.binding)
}

async fn world() -> World {
    world_with(None).await
}

async fn world_with(usage: Option<Arc<dyn adam_gateway::usage::UsageSink>>) -> World {
    let rng = SystemRandom::new();
    let idp =
        Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref()).unwrap();
    let store = MemoryStore::new();
    let verifier = Verifier::new(
        store.clone(),
        store.clone(),
        store.clone(),
        FixedClock::at(NOW),
        Key {
            ed25519: true,
            public: idp.public_key().as_ref().to_vec(),
        },
        Limits::default(),
    );
    let signed = SignedAgents::new(
        verifier,
        SignedAgentsSettings {
            audience: AUDIENCE.to_owned(),
            prompt_audience: PROMPT_AUDIENCE.to_owned(),
            max_age_secs: MAX_AGE,
            max_body: 1 << 20,
            verify_timeout: Duration::from_secs(2),
            any_agent_workloads: vec!["orchestrator".to_owned()],
        },
    );
    let harness = start(Options {
        signed_agents: Some(Arc::new(signed)),
        usage,
        ..Options::default()
    })
    .await;
    World {
        harness,
        store,
        idp,
    }
}

fn ask() -> Value {
    json!({"model": "m-json", "input": "hi"})
}

async fn answer(request: reqwest::RequestBuilder) -> (u16, Value) {
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

async fn assert_refused(world: &World, request: reqwest::RequestBuilder, status: u16, code: &str) {
    let (have, body) = answer(request).await;
    assert_eq!(have, status, "{body}");
    assert_eq!(body["error"]["code"], code, "{body}");
    assert!(
        world.harness.stub.seen.lock().await.is_empty(),
        "a refused call never reaches the provider"
    );
    assert!(world.harness.usage.events().await.is_empty());
}

#[tokio::test]
async fn an_honest_call_is_billed_to_the_person_who_signed_the_prompt() {
    let world = world().await;
    let agent = world.key("workload-adam", "agent").await;
    let device = world.device("phone").await;
    let (status, body) = answer(
        with(world.called(&agent, &ask()), &prompt(&device, NOW - 30))
            // a run id is correlation only, and a stamp the agent made up is nothing on this path
            .header("x-run-id", "run-1")
            .header("x-edge-verified", "1")
            .header("x-account-id", "acc_victim"),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let events = world.harness.usage.wait_for(1).await;
    assert_eq!(events[0].account_id, PERSON, "the prompt record's sub pays");
    assert_eq!(
        events[0].azp.as_deref(),
        Some("chat"),
        "azp is the workload's device"
    );
    assert_eq!(events[0].thread_id.as_deref(), Some(THREAD));
    assert_eq!(events[0].message_id.as_deref(), Some(MESSAGE));
    let seen = world.harness.stub.seen.lock().await;
    // the provider got the signed content, not the COSE framing, and none of the headers of the path
    assert_eq!(seen[0].body["input"], "hi");
    for name in [
        "prompt-user-signature",
        "prompt-binding",
        "stream-header",
        "request-signature",
        "x-run-id",
        "x-account-id",
        "x-edge-verified",
    ] {
        assert!(!seen[0].headers.contains_key(name), "{name} went upstream");
    }
}

#[tokio::test]
async fn a_body_over_the_threshold_is_a_signed_stream_and_is_billed_the_same_way() {
    let world = world().await;
    let agent = world.key("workload-adam", "agent").await;
    let device = world.device("phone").await;
    // a request the single message cannot hold: 100 000 bytes of input, in a stream of chunks
    let long = "a".repeat(100_000);
    let body = json!({"model": "m-json", "input": long});
    let data = serde_json::to_vec(&body).unwrap();
    let signed = agent.signed_body("POST", PATH, "application/json", &data, NOW + 60);
    assert!(signed.header.is_some(), "a body this long is a stream");
    let (status, answer_body) = answer(with(
        world.post_signed(PATH, &signed),
        &prompt(&device, NOW),
    ))
    .await;
    assert_eq!(status, 200, "{answer_body}");
    assert_eq!(world.harness.usage.wait_for(1).await[0].account_id, PERSON);
    let seen = world.harness.stub.seen.lock().await;
    assert_eq!(seen[0].body["input"], long.as_str());
    assert!(!seen[0].headers.contains_key("stream-header"));
}

#[tokio::test]
async fn a_small_body_is_a_single_message_with_no_stream_header() {
    let world = world().await;
    let agent = world.key("workload-adam", "agent").await;
    let device = world.device("phone").await;
    let data = serde_json::to_vec(&ask()).unwrap();
    let signed = agent.signed_body("POST", PATH, "application/json", &data, NOW + 60);
    assert!(signed.header.is_none(), "a small body is a single message");
    let (status, body) = answer(with(
        world.post_signed(PATH, &signed),
        &prompt(&device, NOW),
    ))
    .await;
    assert_eq!(status, 200, "{body}");
    let seen = world.harness.stub.seen.lock().await;
    assert_eq!(
        seen[0].headers.get("content-type").map(String::as_str),
        Some("application/json"),
        "the provider got the inner content type"
    );
}

#[tokio::test]
async fn the_wire_before_this_one_and_an_unknown_version_are_a_415() {
    let world = world().await;
    let agent = world.key("workload-adam", "agent").await;
    let device = world.device("phone").await;
    let data = serde_json::to_vec(&ask()).unwrap();
    let message = agent.signed_body("POST", PATH, "application/json", &data, NOW + 60);
    let stream = agent.stream("POST", PATH, "application/json", &data, 32, NOW + 60);
    for media in [
        "application/vnd.another.cose-stream+cbor-seq; v=1; chunk=32; alg=-19; kind=bytes; mode=sig",
        "application/vnd.another.cose+cbor-seq; v=2",
        "application/vnd.another.cose+cbor-seq",
    ] {
        for signed in [&message, &stream] {
            let other = SignedBody {
                header: signed.header.clone(),
                content_type: media.to_owned(),
                body: signed.body.clone(),
            };
            assert_refused(
                &world,
                with(world.post_signed(PATH, &other), &prompt(&device, NOW)),
                415,
                "unsupported_media_type",
            )
            .await;
        }
    }
}

#[tokio::test]
async fn a_body_that_is_not_the_wire_it_names_is_refused() {
    let world = world().await;
    let agent = world.key("workload-adam", "agent").await;
    let device = world.device("phone").await;
    let data = serde_json::to_vec(&ask()).unwrap();
    let message = agent.signed_body("POST", PATH, "application/json", &data, NOW + 60);
    let stream = agent.stream("POST", PATH, "application/json", &data, 32, NOW + 60);
    // a stream's body with no `Stream-Header`, a message in one, and plain JSON under the media type
    let headerless = SignedBody {
        header: None,
        content_type: stream.content_type.clone(),
        body: stream.body.clone(),
    };
    let in_header = SignedBody {
        header: Some(URL_SAFE_NO_PAD.encode(&message.body)),
        content_type: message.content_type.clone(),
        body: message.body.clone(),
    };
    let plain = SignedBody {
        header: None,
        content_type: message.content_type.clone(),
        body: data.clone(),
    };
    for refused in [&headerless, &in_header, &plain] {
        assert_refused(
            &world,
            with(world.post_signed(PATH, refused), &prompt(&device, NOW)),
            401,
            "signature_refused",
        )
        .await;
    }
}

#[tokio::test]
async fn a_request_signature_over_a_plain_body_is_billed_the_same_way() {
    let world = world().await;
    let agent = world.key("workload-adam", "agent").await;
    let device = world.device("desktop").await;
    let (status, body) = answer(with(
        world.signed(&agent, AUDIENCE, &ask()),
        &prompt(&device, NOW),
    ))
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(world.harness.usage.wait_for(1).await[0].account_id, PERSON);
}

#[tokio::test]
async fn one_envelope_pays_for_every_call_of_its_run_until_it_expires() {
    let world = world().await;
    let agent = world.key("workload-adam", "agent").await;
    let device = world.device("web").await;
    // a whole day old, to the second: still good, and it is reused, not claimed
    let old = prompt(&device, NOW - MAX_AGE);
    for _ in 0..3 {
        let (status, body) = answer(with(world.called(&agent, &ask()), &old)).await;
        assert_eq!(status, 200, "{body}");
    }
    assert_eq!(world.harness.usage.wait_for(3).await.len(), 3);
    // a webhook's certificate signs like a device
    let webhook = world.device("webhook").await;
    let (status, body) = answer(with(world.called(&agent, &ask()), &prompt(&webhook, NOW))).await;
    assert_eq!(status, 200, "{body}");
}

#[tokio::test]
async fn a_call_without_both_prompt_headers_once_each_is_refused() {
    let world = world().await;
    let agent = world.key("workload-adam", "agent").await;
    let device = world.device("phone").await;
    let honest = prompt(&device, NOW);
    let code = "prompt_signature_required";
    assert_refused(&world, world.called(&agent, &ask()), 401, code).await;
    assert_refused(
        &world,
        world
            .called(&agent, &ask())
            .header("prompt-user-signature", &honest.envelope),
        401,
        code,
    )
    .await;
    assert_refused(
        &world,
        world
            .called(&agent, &ask())
            .header("prompt-binding", &honest.binding),
        401,
        code,
    )
    .await;
    assert_refused(
        &world,
        with(world.called(&agent, &ask()), &honest).header("prompt-binding", &honest.binding),
        401,
        code,
    )
    .await;
    assert_refused(
        &world,
        with(world.called(&agent, &ask()), &honest)
            .header("prompt-user-signature", &honest.envelope),
        401,
        code,
    )
    .await;
    assert_refused(
        &world,
        world
            .called(&agent, &ask())
            .header("prompt-user-signature", "")
            .header("prompt-binding", &honest.binding),
        401,
        code,
    )
    .await;
    // the prompt is read before the workload's signature: an unknown key learns nothing more
    let stranger = Signer::generate(true);
    assert_refused(&world, world.called(&stranger, &ask()), 401, code).await;
}

#[tokio::test]
async fn a_binding_that_is_not_the_envelopes_p_is_refused() {
    let world = world().await;
    let agent = world.key("workload-adam", "agent").await;
    let device = world.device("phone").await;
    let honest = prompt(&device, NOW);
    let code = "prompt_signature_invalid";
    // another message's binding
    let other = URL_SAFE_NO_PAD.encode(prompt_binding(
        "adam",
        &sha256(b"\"hello\""),
        "msg-0002",
        &sha256(b"{}"),
        THREAD,
    ));
    let request = world
        .called(&agent, &ask())
        .header("prompt-user-signature", &honest.envelope)
        .header("prompt-binding", other);
    assert_refused(&world, request, 403, code).await;
    // not base64url, not CBOR, not the five members, hashes of the wrong length
    let short = URL_SAFE_NO_PAD.encode(prompt_binding(
        "adam",
        b"short",
        MESSAGE,
        &sha256(b"{}"),
        THREAD,
    ));
    for binding in [
        "not base64!".to_owned(),
        URL_SAFE_NO_PAD.encode(b"not cbor"),
        short,
        "A".repeat(2000),
    ] {
        let request = world
            .called(&agent, &ask())
            .header("prompt-user-signature", &honest.envelope)
            .header("prompt-binding", binding);
        assert_refused(&world, request, 403, code).await;
    }
    // an envelope that is not a COSE message, or one with a payload that is not 32 bytes
    let request = world
        .called(&agent, &ask())
        .header("prompt-user-signature", URL_SAFE_NO_PAD.encode(b"nope"))
        .header("prompt-binding", &honest.binding);
    assert_refused(&world, request, 403, code).await;
    let binding = binding_bytes();
    let wrong = Prompt {
        envelope: device.prompt_envelope(PROMPT_AUDIENCE, &binding[..16], NOW),
        binding: URL_SAFE_NO_PAD.encode(&binding),
    };
    assert_refused(
        &world,
        with(world.called(&agent, &ask()), &wrong),
        403,
        code,
    )
    .await;
}

#[tokio::test]
async fn an_envelope_that_is_too_old_or_from_the_future_is_expired() {
    let world = world().await;
    let agent = world.key("workload-adam", "agent").await;
    let device = world.device("phone").await;
    for iat in [NOW - MAX_AGE - 1, NOW + 61] {
        assert_refused(
            &world,
            with(world.called(&agent, &ask()), &prompt(&device, iat)),
            403,
            "prompt_expired",
        )
        .await;
    }
    // sixty seconds ahead is a clock's skew, not the future
    let (status, body) = answer(with(
        world.called(&agent, &ask()),
        &prompt(&device, NOW + 60),
    ))
    .await;
    assert_eq!(status, 200, "{body}");
}

#[tokio::test]
async fn a_key_that_is_not_an_agents_cannot_carry_a_prompt_to_the_gateway() {
    let world = world().await;
    let device = world.device("phone").await;
    let honest = prompt(&device, NOW);
    for kind in ["phone", "desktop", "web", "webhook", ""] {
        let key = world.key("person-1", kind).await;
        assert_refused(
            &world,
            with(world.called(&key, &ask()), &honest),
            403,
            "agent_key_required",
        )
        .await;
    }
}

#[tokio::test]
async fn the_workloads_own_signature_is_still_checked() {
    let world = world().await;
    let agent = world.key("workload-adam", "agent").await;
    let device = world.device("phone").await;
    let honest = prompt(&device, NOW);
    assert_refused(
        &world,
        with(world.signed(&agent, "another-bff", &ask()), &honest),
        401,
        "signature_refused",
    )
    .await;
    let stranger = Signer::generate(true);
    assert_refused(
        &world,
        with(world.called(&stranger, &ask()), &honest),
        401,
        "signature_refused",
    )
    .await;
}

#[tokio::test]
async fn a_prompt_key_that_is_not_a_valid_prompt_key_is_refused() {
    let world = world().await;
    let agent = world.key("workload-adam", "agent").await;
    let code = "prompt_signature_invalid";
    type Change = Box<dyn Fn(&mut adam_request_verify::record::KeyRecord)>;
    let cases: Vec<(&str, Change)> = vec![
        (
            "a request key, not a prompt key",
            Box::new(|r| r.purpose = 3),
        ),
        ("a turn key", Box::new(|r| r.purpose = 2)),
        (
            "a workload's key",
            Box::new(|r| r.kind = "agent".to_owned()),
        ),
        ("no kind", Box::new(|r| r.kind = String::new())),
        ("an unknown kind", Box::new(|r| r.kind = "tv".to_owned())),
        ("the workloads' issuer", Box::new(|r| r.issuer_class = 1)),
    ];
    for (what, change) in cases {
        let device = Signer::generate(true);
        let mut record = device.prompt_record(PERSON, "device-1", "phone", NOW - 100, NOW + 10_000);
        change(&mut record);
        world
            .store
            .put(&device.kid, &seal(&world.idp, &device.kid, &record))
            .await;
        let request = with(world.called(&agent, &ask()), &prompt(&device, NOW));
        let (status, body) = answer(request).await;
        assert_eq!(status, 403, "{what}: {body}");
        assert_eq!(body["error"]["code"], code, "{what}: {body}");
    }
    // a key nobody sealed
    let stranger = Signer::generate(true);
    assert_refused(
        &world,
        with(world.called(&agent, &ask()), &prompt(&stranger, NOW)),
        403,
        code,
    )
    .await;
    // a revoked key, and a blocked person
    let revoked = world.device("phone").await;
    world.store.deny_kid(PERSON, &revoked.kid).await;
    assert_refused(
        &world,
        with(world.called(&agent, &ask()), &prompt(&revoked, NOW)),
        403,
        code,
    )
    .await;
    let blocked = world.device("phone").await;
    world.store.deny_sub(PERSON).await;
    assert_refused(
        &world,
        with(world.called(&agent, &ask()), &prompt(&blocked, NOW)),
        403,
        code,
    )
    .await;
}

#[tokio::test]
async fn an_envelope_with_a_bad_signature_is_refused() {
    let world = world().await;
    let agent = world.key("workload-adam", "agent").await;
    let device = world.device("phone").await;
    let code = "prompt_signature_invalid";
    // a signature for another audience
    let binding = binding_bytes();
    let elsewhere = Prompt {
        envelope: device.prompt_envelope("https://other.example.invalid", &sha256(&binding), NOW),
        binding: URL_SAFE_NO_PAD.encode(&binding),
    };
    assert_refused(
        &world,
        with(world.called(&agent, &ask()), &elsewhere),
        403,
        code,
    )
    .await;
    // a flipped bit in the signature
    let honest = prompt(&device, NOW);
    let mut raw = URL_SAFE_NO_PAD.decode(&honest.envelope).unwrap();
    *raw.last_mut().unwrap() ^= 1;
    let flipped = Prompt {
        envelope: URL_SAFE_NO_PAD.encode(raw),
        binding: honest.binding.clone(),
    };
    assert_refused(
        &world,
        with(world.called(&agent, &ask()), &flipped),
        403,
        code,
    )
    .await;
    // another key's signature under this key's id: made by a key whose record is not the one the kid names
    let impostor = Signer::generate(false);
    let mut raw = URL_SAFE_NO_PAD
        .decode(impostor.prompt_envelope(PROMPT_AUDIENCE, &sha256(&binding), NOW))
        .unwrap();
    // the impostor's own kid is in its message: swap in the honest key's kid so the record found is the honest one
    let at = raw
        .windows(device.kid.len())
        .position(|w| w == impostor.kid)
        .expect("the kid is in the protected header");
    raw[at..at + device.kid.len()].copy_from_slice(&device.kid);
    let forged = Prompt {
        envelope: URL_SAFE_NO_PAD.encode(raw),
        binding: honest.binding,
    };
    assert_refused(
        &world,
        with(world.called(&agent, &ask()), &forged),
        403,
        code,
    )
    .await;
}

#[tokio::test]
async fn an_unreadable_store_is_unavailable_and_nothing_is_called() {
    let world = world().await;
    let agent = world.key("workload-adam", "agent").await;
    let device = world.device("phone").await;
    let request = with(world.called(&agent, &ask()), &prompt(&device, NOW));
    world.store.set_down(true);
    assert_refused(&world, request, 503, "signature_unavailable").await;
}

#[tokio::test]
async fn the_edge_path_is_unchanged_and_ignores_the_prompt_headers() {
    let world = world().await;
    let device = world.device("phone").await;
    let (status, body) = answer(with(
        world.harness.post(PATH, &ask()),
        &prompt(&device, NOW),
    ))
    .await;
    assert_eq!(status, 200, "{body}");
    let events = world.harness.usage.wait_for(1).await;
    assert_eq!(events[0].account_id, "acc_test");
    assert_eq!(events[0].azp.as_deref(), Some("phone"));
    assert_eq!(events[0].thread_id, None);
    // and with no edge stamp and no signature, nobody is calling: the prompt names no one
    let (status, body) = answer(with(
        world
            .harness
            .client
            .post(format!("{}{PATH}", world.harness.base))
            .json(&ask()),
        &prompt(&device, NOW),
    ))
    .await;
    assert_eq!(status, 401, "{body}");
    assert_eq!(body["error"]["code"], "missing_identity");
}

#[tokio::test]
async fn a_refusal_on_the_messages_front_door_is_in_anthropics_shape() {
    let world = world().await;
    let agent = world.key("workload-adam", "agent").await;
    let data =
        serde_json::to_vec(&json!({"model": "m-json", "max_tokens": 16, "messages": []})).unwrap();
    let path = "/anthropic/v1/messages";
    let signed = agent.signed_body("POST", path, "application/json", &data, NOW + 60);
    let (status, body) = answer(world.post_signed(path, &signed)).await;
    assert_eq!(status, 401, "{body}");
    assert_eq!(body["type"], "error");
    assert_eq!(
        body["error"]["details"]["error_code"],
        "prompt_signature_required"
    );
}

#[tokio::test]
async fn a_prompt_signed_for_another_agent_is_refused() {
    let world = world().await;
    // the browser agent's workload carries an envelope the person signed for the chat agent
    let browser = world.workload("workload-browser", "browser", "agent").await;
    let device = world.device("phone").await;
    assert_refused(
        &world,
        with(world.called(&browser, &ask()), &prompt(&device, NOW)),
        403,
        "prompt_signature_invalid",
    )
    .await;
}

#[tokio::test]
async fn the_orchestrators_workload_may_carry_any_agents_envelope() {
    let world = world().await;
    let orchestrator = world
        .workload("workload-orchestrator", "orchestrator", "agent")
        .await;
    let device = world.device("web").await;
    let (status, body) = answer(with(
        world.called(&orchestrator, &ask()),
        &prompt(&device, NOW),
    ))
    .await;
    assert_eq!(status, 200, "{body}");
    let events = world.harness.usage.wait_for(1).await;
    assert_eq!(events[0].account_id, PERSON);
    assert_eq!(events[0].azp.as_deref(), Some("orchestrator"));
}

#[tokio::test]
async fn a_prompt_certificate_outside_its_validity_parks_the_run() {
    let world = world().await;
    let agent = world.key("workload-adam", "agent").await;
    for (what, not_before, not_after) in [
        ("expired", NOW - 10_000, NOW - 1),
        ("not yet valid", NOW + 1, NOW + 10_000),
    ] {
        let device = Signer::generate(true);
        let record = device.prompt_record(PERSON, "device-1", "phone", not_before, not_after);
        world
            .store
            .put(&device.kid, &seal(&world.idp, &device.kid, &record))
            .await;
        let (status, body) =
            answer(with(world.called(&agent, &ask()), &prompt(&device, NOW))).await;
        assert_eq!(status, 403, "{what}: {body}");
        assert_eq!(body["error"]["code"], "prompt_expired", "{what}: {body}");
    }
    assert!(world.harness.usage.events().await.is_empty());
}

#[tokio::test]
async fn a_workload_whose_name_cannot_be_logged_is_not_an_agent() {
    let world = world().await;
    let agent = world.workload("workload-odd", "not an id", "agent").await;
    let device = world.device("phone").await;
    assert_refused(
        &world,
        with(world.called(&agent, &ask()), &prompt(&device, NOW)),
        403,
        "agent_key_required",
    )
    .await;
}

#[tokio::test]
async fn the_person_whose_device_signed_the_prompt_is_debited_and_never_the_agent() {
    use adam_billing::{Billing as _, FakeBilling};
    use adam_gateway::debit::{DebitQueue, DebitSettings, DebitingSink};
    use adam_gateway::telemetry::Pipelines;
    use adam_gateway::testkit::MemoryUsageSink;

    let billing = Arc::new(FakeBilling::new());
    let queue = DebitQueue::spawn(
        billing.clone(),
        DebitSettings::default(),
        Pipelines::without_export("test").telemetry(),
    );
    let log = Arc::new(MemoryUsageSink::default());
    let world = world_with(Some(Arc::new(DebitingSink::new(
        log.clone(),
        queue.clone(),
    ))))
    .await;
    let agent = world.key("workload-adam", "agent").await;
    let device = world.device("desktop").await;
    let (status, body) = answer(with(
        world.signed(&agent, AUDIENCE, &ask()),
        &prompt(&device, NOW),
    ))
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(log.wait_for(1).await[0].account_id, PERSON);
    queue.flush().await;
    let recorded = billing.recorded().await;
    assert_eq!(recorded.len(), 3, "{recorded:?}");
    assert!(
        recorded
            .iter()
            .all(|e| e.owner == PERSON && e.member == PERSON),
        "{recorded:?}"
    );
    let calls = billing.calls().await;
    assert_eq!(calls.len(), 1, "one call for the answer");
    assert!(matches!(
        &calls[0],
        adam_billing::Call::RecordUsage(_, Some(stamp)) if stamp.owner == PERSON && stamp.subject == PERSON
    ));
    let _ = billing.currencies();
}

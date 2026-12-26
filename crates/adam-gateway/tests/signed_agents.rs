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
        self.device_of(PERSON, kind).await
    }

    /// The prompt key of the person `sub`.
    async fn device_of(&self, sub: &str, kind: &str) -> Signer {
        let signer = Signer::generate(false);
        let record = signer.prompt_record(sub, "device-1", kind, NOW - 100, NOW + 10_000);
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
    world_built(usage, Limits::default(), |_| {}).await
}

/// A world with the signed path's own limits, and the harness's options changed by `tweak`.
async fn world_built(
    usage: Option<Arc<dyn adam_gateway::usage::UsageSink>>,
    limits: Limits,
    tweak: impl FnOnce(&mut Options),
) -> World {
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
        limits,
    );
    let signed = SignedAgents::new(
        verifier,
        SignedAgentsSettings {
            audience: AUDIENCE.to_owned(),
            prompt_audience: PROMPT_AUDIENCE.to_owned(),
            max_age_secs: MAX_AGE,
            max_body: 1 << 20,
            verify_timeout: Duration::from_secs(2),
            any_agent_workloads: vec!["orchestrator".to_owned(), "ns/sa".to_owned()],
        },
    );
    let mut options = Options {
        signed_agents: Some(Arc::new(signed)),
        usage,
        ..Options::default()
    };
    tweak(&mut options);
    let harness = start(options).await;
    World {
        harness,
        store,
        idp,
    }
}

fn ask() -> Value {
    json!({"model": "m-json", "input": "hi"})
}

/// The answer to a call. A refusal on the signed path is never JSON: it is read as the signed wire's compact answer (item 0,
/// then CrateStack's `{code, message, details: {error_code}}`) and given back in the shape the JSON body had, `{"error":
/// {"code", "message"}}`, with the gateway's own code, so each test says what it always said. A success is JSON.
async fn answer(request: reqwest::RequestBuilder) -> (u16, Value) {
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get("content-type")
        .map(|v| v.to_str().unwrap().to_owned())
        .unwrap_or_default();
    if status < 400 {
        return (status, response.json().await.unwrap_or(Value::Null));
    }
    assert_eq!(
        content_type, WIRE,
        "a refusal of the signed path is never JSON"
    );
    let (code, message, error_code) = compact(&response.bytes().await.unwrap());
    assert!(!code.is_empty());
    (
        status,
        json!({"error": {"code": error_code, "message": message}}),
    )
}

/// An answer read as JSON, whatever its status: the edge path's.
async fn answer_json(request: reqwest::RequestBuilder) -> (u16, Value) {
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

/// The media type of a signed answer.
const WIRE: &str = "application/vnd.another.cose+cbor-seq; v=1";

/// A compact refusal read with the stream codec's decoder and then as CBOR: the CrateStack `code`, the `message` and the
/// gateway's `error_code`.
fn compact(body: &[u8]) -> (String, String, String) {
    let mut decoder = adam_cose_stream::AnswerDecoder::new();
    let pushed = decoder.push(body).expect("item 0 of an answer");
    assert_eq!(
        pushed.choice,
        Some(adam_cose_stream::AnswerConfig::named(
            adam_cose_stream::Kind::Bytes
        ))
    );
    let mut rest = pushed.body;
    let item: ciborium::Value = ciborium::de::from_reader(&mut rest).expect("one CBOR item");
    assert!(rest.is_empty(), "nothing after the error");
    let text = |v: &ciborium::Value, key: &str| -> Option<ciborium::Value> {
        let ciborium::Value::Map(entries) = v else {
            return None;
        };
        entries.iter().find_map(|(k, v)| match k {
            ciborium::Value::Text(k) if k == key => Some(v.clone()),
            _ => None,
        })
    };
    let string = |v: Option<ciborium::Value>| match v {
        Some(ciborium::Value::Text(s)) => s,
        other => panic!("a text, got {other:?}"),
    };
    let details = text(&item, "details").expect("details");
    (
        string(text(&item, "code")),
        string(text(&item, "message")),
        string(text(&details, "error_code")),
    )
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
async fn every_app_a_person_uses_signs_a_prompt() {
    let world = world().await;
    let agent = world.key("workload-adam", "agent").await;
    // the Android app handed out directly signs as `phone-direct`, as the edge stamps it
    for kind in ["phone", "phone-direct", "desktop", "web"] {
        let device = world.device(kind).await;
        let (status, body) =
            answer(with(world.called(&agent, &ask()), &prompt(&device, NOW))).await;
        assert_eq!(status, 200, "{kind}: {body}");
    }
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
    for kind in ["phone", "phone-direct", "desktop", "web", "webhook", ""] {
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
    // and with no edge stamp and no signature, nobody is calling: the prompt names no one. This is the edge path, not the
    // signed one: its refusal is the JSON it always was
    let (status, body) = answer_json(with(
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
async fn a_refusal_on_the_messages_front_door_is_compact_too_and_not_anthropics_json() {
    let world = world().await;
    let agent = world.key("workload-adam", "agent").await;
    let data =
        serde_json::to_vec(&json!({"model": "m-json", "max_tokens": 16, "messages": []})).unwrap();
    let path = "/anthropic/v1/messages";
    let signed = agent.signed_body("POST", path, "application/json", &data, NOW + 60);
    let (status, body) = answer(world.post_signed(path, &signed)).await;
    assert_eq!(status, 401, "{body}");
    // the same code the Anthropic-shaped body carried as `error.details.error_code`
    assert_eq!(body["error"]["code"], "prompt_signature_required");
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
async fn the_orchestrators_workload_leaf_of_kind_orchestrator_is_accepted() {
    let world = world().await;
    // The identity provider's workload leaf: kind `orchestrator`, named `<namespace>/<serviceaccount>`.
    let leaf = world
        .workload("orchestrator:ns/sa", "ns/sa", "orchestrator")
        .await;
    let device = world.device("web").await;
    // The envelope is bound to `chat`: the leaf's name is on the list of workloads that may carry another's.
    let (status, body) = answer(with(world.called(&leaf, &ask()), &prompt(&device, NOW))).await;
    assert_eq!(status, 200, "{body}");
    let events = world.harness.usage.wait_for(1).await;
    assert_eq!(events[0].account_id, PERSON);
    assert_eq!(events[0].azp.as_deref(), Some("ns/sa"));
}

#[tokio::test]
async fn a_leaf_of_another_kind_or_a_name_with_two_slashes_is_not_a_workload_here() {
    let world = world().await;
    let device = world.device("web").await;
    for (name, kind) in [
        ("ns/sa", "phone"),
        ("ns/sa", "web"),
        ("ns/sa", "Orchestrator"),
        ("ns/sa", "workload"),
        ("a/b/c", "orchestrator"),
        ("/sa", "orchestrator"),
        ("ns/", "orchestrator"),
    ] {
        let key = world.workload("orchestrator:x", name, kind).await;
        assert_refused(
            &world,
            with(world.called(&key, &ask()), &prompt(&device, NOW)),
            403,
            "agent_key_required",
        )
        .await;
    }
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

/// A refusal as the caller sees it, read with the codecs: the status, the headers and the three words of the compact form.
struct Refused {
    status: u16,
    headers: reqwest::header::HeaderMap,
    code: String,
    message: String,
    error_code: String,
}

/// Send `request`, and read its refusal as the signed wire's compact answer. A JSON body, another media type or a body that
/// does not decode fails the test.
async fn refused(request: reqwest::RequestBuilder) -> Refused {
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    assert!(status >= 400, "a refusal, not {status}");
    let content_type = headers.get("content-type").map(|v| v.to_str().unwrap());
    let body = response.bytes().await.unwrap();
    assert_eq!(
        content_type,
        Some(WIRE),
        "never JSON, status {status}: {}",
        String::from_utf8_lossy(&body)
    );
    assert!(
        serde_json::from_slice::<Value>(&body).is_err(),
        "never JSON, status {status}"
    );
    let (code, message, error_code) = compact(&body);
    Refused {
        status,
        headers,
        code,
        message,
        error_code,
    }
}

#[tokio::test]
async fn no_refusal_on_the_signed_path_is_json() {
    use adam_gateway::budget::{BudgetDecision, BudgetMode, BudgetUnavailable};
    use adam_gateway::testkit::FixedBudget;
    use adam_request_verify::verify::Limits as VerifyLimits;

    // the signed path's own: 401, 403, 413, 415, 503
    let world = world().await;
    let agent = world.key("workload-adam", "agent").await;
    let device = world.device("phone").await;
    let honest = || with(world.called(&agent, &ask()), &prompt(&device, NOW));
    let data = serde_json::to_vec(&ask()).unwrap();
    let no_prompt = world.called(&agent, &ask());
    let r = refused(no_prompt).await;
    assert_eq!(
        (r.status, r.code.as_str(), r.error_code.as_str()),
        (401, "unauthenticated", "prompt_signature_required")
    );
    assert!(!r.message.is_empty());
    let r = refused(with(
        world.called(&agent, &ask()),
        &Prompt {
            envelope: prompt(&device, NOW).envelope,
            binding: URL_SAFE_NO_PAD.encode(b"not a binding"),
        },
    ))
    .await;
    assert_eq!((r.status, r.code.as_str()), (403, "permission_denied"));
    let r = refused(with(
        world.called(&world.key("w", "phone").await, &ask()),
        &prompt(&device, NOW),
    ))
    .await;
    assert_eq!(
        (r.status, r.code.as_str(), r.error_code.as_str()),
        (403, "permission_denied", "agent_key_required")
    );
    let big = vec![b'x'; (1 << 20) + 64];
    let signed = agent.signed_body("POST", PATH, "application/octet-stream", &big, NOW + 60);
    let r = refused(with(
        world.post_signed(PATH, &signed),
        &prompt(&device, NOW),
    ))
    .await;
    assert_eq!(
        (r.status, r.code.as_str(), r.error_code.as_str()),
        (413, "invalid_argument", "request_too_large")
    );
    let old = SignedBody {
        header: None,
        content_type: "application/vnd.another.cose+cbor-seq; v=2".to_owned(),
        body: data.clone(),
    };
    let r = refused(with(world.post_signed(PATH, &old), &prompt(&device, NOW))).await;
    assert_eq!(
        (r.status, r.code.as_str(), r.error_code.as_str()),
        (415, "invalid_argument", "unsupported_media_type")
    );
    world.store.set_down(true);
    let r = refused(honest()).await;
    assert_eq!(
        (r.status, r.code.as_str(), r.error_code.as_str()),
        (503, "unavailable", "signature_unavailable")
    );

    // the key over its rate limit: 429 with `Retry-After`
    let world = world_built(
        None,
        VerifyLimits {
            key_requests: 1,
            ..VerifyLimits::default()
        },
        |_| {},
    )
    .await;
    let agent = world.key("workload-adam", "agent").await;
    let device = world.device("phone").await;
    let call = || with(world.called(&agent, &ask()), &prompt(&device, NOW));
    assert_eq!(call().send().await.unwrap().status(), 200);
    let r = refused(call()).await;
    assert_eq!(
        (r.status, r.code.as_str(), r.error_code.as_str()),
        (429, "resource_exhausted", "rate_limited")
    );

    // the model's rate limit for the person: 429, and `Retry-After` stays
    let world = world_built(None, VerifyLimits::default(), |options| {
        options.limits = Some(common::LimitsSetup {
            window_secs: 60,
            default: None,
            models: std::collections::BTreeMap::from([(
                "m-json".to_owned(),
                adam_gateway::config::ModelLimitSection {
                    per_account: Some(1),
                    total: None,
                },
            )]),
            store: MemoryStore::new(),
            clock: FixedClock::at(NOW),
        });
    })
    .await;
    let agent = world.key("workload-adam", "agent").await;
    let device = world.device("phone").await;
    let call = || with(world.called(&agent, &ask()), &prompt(&device, NOW));
    assert_eq!(call().send().await.unwrap().status(), 200);
    let r = refused(call()).await;
    assert_eq!((r.status, r.code.as_str()), (429, "resource_exhausted"));
    assert!(r.headers.contains_key("retry-after"), "Retry-After stays");

    // the budget: 402 for a spent balance, 503 when it cannot be read
    for (decision, status, code, error_code) in [
        (
            Ok(BudgetDecision::Exhausted),
            402,
            "resource_exhausted",
            "budget_exhausted",
        ),
        (
            Err(BudgetUnavailable),
            503,
            "unavailable",
            "budget_unavailable",
        ),
    ] {
        let world = world_built(None, VerifyLimits::default(), |options| {
            options.budget = Some((BudgetMode::Enforce, Arc::new(FixedBudget(decision))));
        })
        .await;
        let agent = world.key("workload-adam", "agent").await;
        let device = world.device("phone").await;
        let r = refused(with(world.called(&agent, &ask()), &prompt(&device, NOW))).await;
        assert_eq!(
            (r.status, r.code.as_str(), r.error_code.as_str()),
            (status, code, error_code)
        );
    }

    // the request, the router and the provider's own refusal before any answer began
    let world = world_with(None).await;
    let agent = world.key("workload-adam", "agent").await;
    let device = world.device("phone").await;
    let as_agent = |path: &str, body: &Value| {
        let data = serde_json::to_vec(body).unwrap();
        let signed = agent.signed_body("POST", path, "application/json", &data, NOW + 60);
        with(world.post_signed(path, &signed), &prompt(&device, NOW))
    };
    let r = refused(as_agent(PATH, &json!({"model": "m-nope", "input": "hi"}))).await;
    assert_eq!(
        (r.status, r.code.as_str(), r.error_code.as_str()),
        (404, "not_found", "model_not_found")
    );
    let r = refused(as_agent(PATH, &json!({"input": "no model"}))).await;
    assert_eq!((r.status, r.code.as_str()), (400, "invalid_argument"));
    // a path no route has never reaches a handler or the signed path's layer: an empty 404, which is no JSON either
    let response = as_agent("/openai/v1/nope", &ask()).send().await.unwrap();
    assert_eq!(response.status(), 404);
    assert!(response.headers().get("content-type").is_none());
    assert!(response.bytes().await.unwrap().is_empty());
    let r = refused(as_agent("/openai/v1/models", &ask())).await;
    assert_eq!(
        (r.status, r.code.as_str(), r.error_code.as_str()),
        (405, "invalid_argument", "method_not_allowed")
    );
    // the provider answered 429 with its own JSON; the caller gets its words in the compact form
    let r = refused(as_agent(PATH, &json!({"model": "m-fail", "input": "hi"}))).await;
    assert_eq!(
        (r.status, r.code.as_str(), r.message.as_str()),
        (429, "resource_exhausted", "slow down")
    );
    assert_eq!(r.error_code, "provider_error");
}

/// A caller that asks for the model's stream (`Accept: application/cbor-seq`, `adam-llm-stream`) gets the stream's own error
/// item, which its decoder reads as it reads one that comes after the head; the gateway's code is the `Error-Code` header.
/// Any other `Accept`, JSON and SSE included, gets the compact form.
#[tokio::test]
async fn a_caller_of_the_stream_gets_its_error_item_and_any_other_the_compact_form() {
    use adam_llm_stream::{Decoder, ErrorClass, Item};

    let world = world().await;
    let agent = world.key("workload-adam", "agent").await;
    let device = world.device("phone").await;
    let call = |accept: &str, body: &Value| {
        let data = serde_json::to_vec(body).unwrap();
        let signed = agent.signed_body("POST", PATH, "application/json", &data, NOW + 60);
        with(world.post_signed(PATH, &signed), &prompt(&device, NOW)).header("accept", accept)
    };
    for (body, status, class, retryable, code) in [
        (
            json!({"model": "m-nope", "input": "hi"}),
            404,
            ErrorClass::Gateway,
            false,
            "model_not_found",
        ),
        (
            json!({"model": "m-fail", "input": "hi"}),
            429,
            ErrorClass::Provider,
            true,
            "provider_error",
        ),
    ] {
        let response = call("application/cbor-seq", &body).send().await.unwrap();
        assert_eq!(response.status().as_u16(), status);
        assert_eq!(response.headers()["content-type"], "application/cbor-seq");
        assert_eq!(response.headers()["another-stream"], "llm/1");
        assert_eq!(response.headers()["error-code"], code);
        let bytes = response.bytes().await.unwrap();
        let mut decoder = Decoder::new();
        let items = decoder.push(&bytes).unwrap();
        decoder.finish().unwrap();
        match items.as_slice() {
            [
                Item::Error {
                    class: got,
                    retryable: again,
                    message,
                },
            ] => {
                assert_eq!((*got, *again), (class, retryable));
                assert!(!message.is_empty());
            }
            other => panic!("one error item, got {other:?}"),
        }
        // the same call, for a caller that asks for JSON or for SSE, or for nothing
        for accept in ["application/json", "text/event-stream", "*/*"] {
            let r = refused(call(accept, &body)).await;
            assert_eq!(r.status, status, "{accept}");
            assert_eq!(r.error_code, code, "{accept}");
        }
    }
}

// --- the own keys: the internal API's signature, and the person of a signed call -------------------------------------------

#[path = "own_common.rs"]
mod own_common;

/// A signed request to the internal API of the own keys: a `Request-Signature` over the method, the path and the body.
fn internal_request(
    signer: &Signer,
    audience: &str,
    method: &str,
    path: &str,
    body: &[u8],
) -> axum::http::Request<axum::body::Body> {
    let mut request = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header(
            "request-signature",
            signer.request_signature(audience, method, path, None, body, NOW),
        );
    if !body.is_empty() {
        request = request.header("content-type", "application/json");
    }
    request.body(axum::body::Body::from(body.to_vec())).unwrap()
}

/// The internal API admits the orchestrator's workload signature and nothing else: another kind of workload, a person's key,
/// a signature for another audience, a replay, and a call with no signature are all refused.
#[tokio::test]
async fn the_internal_api_of_the_own_keys_admits_only_the_orchestrators_workload_signature() {
    use tower::ServiceExt as _;
    let mut shared = None;
    let world = world_built(None, Limits::default(), |options| {
        shared = options.signed_agents.clone();
    })
    .await;
    let signed = shared.expect("the signed path");
    let own = own_common::world().await;
    let router = adam_gateway::own_keys::internal::router(own.keys.clone(), signed);
    let path = "/internal/own-keys/person-1";

    let leaf = world
        .workload("orchestrator:ns/sa", "ns/sa", "orchestrator")
        .await;
    let request = internal_request(&leaf, AUDIENCE, "GET", path, b"");
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(
        response.status(),
        200,
        "the orchestrator's leaf is admitted"
    );
    let body = axum::body::to_bytes(response.into_body(), 1 << 16)
        .await
        .unwrap();
    let answered: Value = ciborium::from_reader(body.as_ref()).unwrap();
    assert_eq!(answered, json!({"providers": []}));

    // Another kind of workload, even a valid one, is a 403 `forbidden`.
    for (name, kind) in [
        ("workload-adam", "agent"),
        ("someone", "phone"),
        ("x", "web"),
    ] {
        let other = world
            .workload(&format!("{kind}:{name}"), "chat", kind)
            .await;
        let response = router
            .clone()
            .oneshot(internal_request(&other, AUDIENCE, "GET", path, b""))
            .await
            .unwrap();
        assert_eq!(response.status(), 403, "{kind}");
    }
    // A signature for another audience, a signature for another path, none at all: 401.
    let again = world
        .workload("orchestrator:ns/sa", "ns/sa", "orchestrator")
        .await;
    for request in [
        internal_request(&again, "other-service", "GET", path, b""),
        {
            let mut request =
                internal_request(&again, AUDIENCE, "GET", "/internal/own-keys/other", b"");
            *request.uri_mut() = path.parse().unwrap();
            request
        },
        axum::http::Request::builder()
            .method("GET")
            .uri(path)
            .body(axum::body::Body::empty())
            .unwrap(),
    ] {
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), 401);
    }
    // The same signed request twice is a replay.
    let once = internal_request(
        &leaf,
        AUDIENCE,
        "DELETE",
        "/internal/own-keys/person-1",
        b"",
    );
    let (parts, _) = once.into_parts();
    let first = axum::http::Request::from_parts(parts.clone(), axum::body::Body::empty());
    let second = axum::http::Request::from_parts(parts, axum::body::Body::empty());
    assert_eq!(router.clone().oneshot(first).await.unwrap().status(), 204);
    assert_eq!(
        router.clone().oneshot(second).await.unwrap().status(),
        401,
        "a replay"
    );
    // The edge's own stamp opens nothing here.
    let response = router
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("GET")
                .uri(path)
                .header("x-edge-verified", "1")
                .header("x-account-id", "person-1")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
}

/// A signed agent call names the person by the `sub` of the prompt record the gateway verified: the person's own models are in
/// the list that call reads, and nobody else's are.
#[tokio::test]
async fn a_signed_calls_person_is_the_sub_of_the_verified_prompt_record() {
    use adam_gateway::own_keys::OwnProvider;
    use adam_gateway::own_keys::directory::{DirEntry, KeyState};
    use adam_gateway::own_keys::name::OwnModel;
    let own = own_common::world().await;
    let entry = DirEntry {
        eid: String::new(),
        vault_id: own_common::VID.to_owned(),
        version: 1,
        models: vec![OwnModel {
            name: "own.openai.gpt-4.1".into(),
            id: "gpt-4.1".into(),
            label: "GPT".into(),
        }],
        state: KeyState::Ready,
        cap: None,
        last_used_at: None,
    };
    own.dir
        .put(PERSON, OwnProvider::Openai, &entry)
        .await
        .unwrap();
    own.dir
        .put("somebody-else", OwnProvider::Mistral, &entry)
        .await
        .unwrap();
    let keys = own.keys.clone();
    let world = world_built(None, Limits::default(), |options| {
        options.own_keys = Some(keys);
    })
    .await;
    let agent = world.key("workload-adam", "agent").await;
    let device = world.device("phone").await;
    let list = |path: &'static str| {
        let signature = agent.request_signature(AUDIENCE, "GET", path, None, b"", NOW);
        with(
            world
                .harness
                .client
                .get(format!("{}{path}", world.harness.base))
                .header("request-signature", signature),
            &prompt(&device, NOW - 30),
        )
        // What the agent makes up is nothing on this path.
        .header("x-edge-verified", "1")
        .header("x-account-id", "acc_victim")
        .header("x-edge-sub", "acc_victim")
    };
    let response = list("/openai/v1/models").send().await.unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    let ids: Vec<&str> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&"own.openai.gpt-4.1"), "{ids:?}");
    assert!(!ids.iter().any(|id| id.contains("mistral")), "{ids:?}");
}

// --- the own keys: a person's own models, on the signed path alone ------------------------------------------------------------

const OWN_NAME: &str = "own.openai.gpt-4.1";
const OWN_UNKNOWN: &str = "own.openai.nothing";

mod isolation {
    use super::*;
    use adam_gateway::own_keys::checker::Checker;
    use adam_gateway::own_keys::directory::{DirEntry, KeyState, OwnKeyDirectory};
    use adam_gateway::own_keys::name::OwnModel;
    use adam_gateway::own_keys::{OwnKeys, OwnProvider};

    fn entry(state: KeyState) -> DirEntry {
        DirEntry {
            eid: String::new(),
            vault_id: own_common::VID.to_owned(),
            version: 1,
            models: vec![OwnModel {
                name: OWN_NAME.into(),
                id: "gpt-4.1".into(),
                label: "GPT 4.1".into(),
            }],
            state,
            cap: None,
            last_used_at: None,
        }
    }

    struct Rig {
        world: World,
        own: own_common::World,
        keys: Arc<OwnKeys>,
        agent: Signer,
    }

    /// `alice` holds a ready key at openai; the deployment serves `on`.
    async fn rig(on: &[OwnProvider]) -> Rig {
        let own = own_common::world().await;
        let keys = Arc::new(OwnKeys::new(
            on.iter().copied(),
            own.dir.clone(),
            own.vault.clone(),
            Checker::for_stub_servers_only(Default::default(), Duration::from_secs(1)).unwrap(),
            Duration::from_secs(60),
        ));
        own.dir
            .put("alice", OwnProvider::Openai, &entry(KeyState::Ready))
            .await
            .unwrap();
        let shared = keys.clone();
        // The calls on own models are served on the signed path, which this rig is on.
        let calls = Arc::new(
            adam_gateway::own_keys::call::OwnCalls::for_stub_servers_only(
                keys.clone(),
                Arc::new(adam_gateway::own_keys::call::DirectoryMeter::new(
                    own.dir.clone(),
                )),
                Default::default(),
                Duration::from_secs(1),
            ),
        );
        let world = world_built(None, Limits::default(), |options| {
            options.own_keys = Some(shared);
            options.own_calls = Some(calls);
        })
        .await;
        let agent = world.key("workload-adam", "agent").await;
        Rig {
            world,
            own,
            keys,
            agent,
        }
    }

    impl Rig {
        /// A signed GET as `person`.
        async fn get(&self, path: &'static str, person: &str) -> (u16, Value) {
            let device = self.world.device_of(person, "phone").await;
            let signature = self
                .agent
                .request_signature(AUDIENCE, "GET", path, None, b"", NOW);
            answer(with(
                self.world
                    .harness
                    .client
                    .get(format!("{}{path}", self.world.harness.base))
                    .header("request-signature", signature),
                &prompt(&device, NOW - 30),
            ))
            .await
        }

        /// A signed call as `person`.
        async fn call(&self, person: &str, model: &str) -> (u16, Value) {
            let device = self.world.device_of(person, "phone").await;
            answer(with(
                self.world
                    .called(&self.agent, &json!({"model": model, "input": "hi"})),
                &prompt(&device, NOW - 30),
            ))
            .await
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

    fn all_on() -> Vec<OwnProvider> {
        OwnProvider::ALL.to_vec()
    }

    #[tokio::test]
    async fn the_owner_sees_their_models_and_nobody_else_does() {
        let r = rig(&all_on()).await;
        for path in ["/openai/v1/models", "/anthropic/v1/models"] {
            let (status, alice) = r.get(path, "alice").await;
            assert_eq!(status, 200);
            assert!(
                ids(&alice).contains(&OWN_NAME.to_owned()),
                "{path}: {alice}"
            );
            for other in ["bob", "alice2", "ALICE"] {
                let (_, list) = r.get(path, other).await;
                assert!(
                    ids(&list).iter().all(|id| !id.starts_with("own.")),
                    "{other}: {list}"
                );
            }
        }
    }

    /// Whatever an edge-path request says, it is the public list: a person's keys are never read from an identity header.
    #[tokio::test]
    async fn an_edge_stamp_names_no_person() {
        let r = rig(&all_on()).await;
        let public = |extra: &[(&str, &str)]| {
            let mut request = r
                .world
                .harness
                .client
                .get(format!("{}/openai/v1/models", r.world.harness.base))
                .header("x-edge-verified", "1")
                .header("x-account-id", "alice");
            for (name, value) in extra {
                request = request.header(*name, *value);
            }
            request
        };
        for extra in [
            &[][..],
            &[("x-edge-sub", "alice")],
            &[("x-edge-sub", "alice"), ("x-person-id", "alice")],
        ] {
            let list: Value = public(extra).send().await.unwrap().json().await.unwrap();
            assert!(
                ids(&list).iter().all(|id| !id.starts_with("own.")),
                "{extra:?}"
            );
        }
        assert_eq!(
            r.world
                .harness
                .client
                .get(format!(
                    "{}/openai/v1/models/{OWN_NAME}",
                    r.world.harness.base
                ))
                .header("x-edge-verified", "1")
                .header("x-account-id", "alice")
                .header("x-edge-sub", "alice")
                .send()
                .await
                .unwrap()
                .status(),
            404
        );
        // The same holds for a call on the edge path: it is an unknown model.
        let (status, _) = answer_json(
            r.world
                .harness
                .client
                .post(format!("{}/openai/v1/responses", r.world.harness.base))
                .header("x-edge-verified", "1")
                .header("x-account-id", "alice")
                .header("x-edge-sub", "alice")
                .json(&json!({"model": OWN_NAME, "input": "hi"})),
        )
        .await;
        assert_eq!(status, 404);
    }

    fn without(body: &Value, name: &str) -> String {
        body.to_string().replace(name, "<name>")
    }

    #[tokio::test]
    async fn another_person_who_reads_or_calls_the_name_gets_what_an_unknown_name_gets() {
        let r = rig(&all_on()).await;
        r.own
            .vault
            .put(own_common::VID, OwnProvider::Openai, 1, "sk-ALICE")
            .await;
        for prefix in ["/openai/v1/models", "/anthropic/v1/models"] {
            let own_path: &'static str = Box::leak(format!("{prefix}/{OWN_NAME}").into_boxed_str());
            let unknown_path: &'static str =
                Box::leak(format!("{prefix}/{OWN_UNKNOWN}").into_boxed_str());
            assert_eq!(r.get(own_path, "alice").await.0, 200, "{prefix}");
            let (bob_status, bob) = r.get(own_path, "bob").await;
            let (unknown_status, unknown) = r.get(unknown_path, "bob").await;
            assert_eq!((bob_status, unknown_status), (404, 404), "{prefix}");
            assert_eq!(
                without(&bob, OWN_NAME),
                without(&unknown, OWN_UNKNOWN),
                "{prefix}"
            );
        }
        let (status, bob) = r.call("bob", OWN_NAME).await;
        let (unknown_status, unknown) = r.call("bob", OWN_UNKNOWN).await;
        assert_eq!((status, unknown_status), (404, 404));
        assert_eq!(bob["error"]["code"], "model_not_found");
        assert_eq!(without(&bob, OWN_NAME), without(&unknown, OWN_UNKNOWN));
        assert_eq!(r.own.vault.reads(), 0, "bob's call never read alice's key");
        assert_eq!(r.own.stub.hits(), 0);
    }

    /// An organisation's spend never unlocks a person's key: a caller whose account is not the person is shown none.
    #[tokio::test]
    async fn an_account_that_is_not_the_person_is_shown_no_own_model() {
        use adam_gateway::catalogue::{Catalogue, ConfigCatalogue};
        use adam_gateway::identity::Caller;
        use adam_gateway::own_keys::catalogue::OwnKeyCatalogue;
        let own = own_common::world().await;
        own.dir
            .put("alice", OwnProvider::Openai, &entry(KeyState::Ready))
            .await
            .unwrap();
        let catalogue =
            OwnKeyCatalogue::new(Arc::new(ConfigCatalogue::new(vec![])), own.keys.clone());
        let caller = |account: &str, person: Option<&str>| Caller {
            account_id: account.to_owned(),
            person_id: person.map(str::to_owned),
            azp: None,
            thread_id: None,
            message_id: None,
            project: None,
        };
        let names = |models: Vec<Arc<adam_gateway::catalogue::ModelEntry>>| {
            models.iter().map(|m| m.id.clone()).collect::<Vec<_>>()
        };
        let own_account = caller("alice", Some("alice"));
        assert_eq!(
            names(catalogue.models(Some(&own_account)).await),
            [OWN_NAME]
        );
        assert!(
            catalogue
                .model(Some(&own_account), OWN_NAME)
                .await
                .is_some()
        );
        for refused in [
            caller("an-organisation", Some("alice")),
            caller("alice", None),
            caller("alice", Some("bob")),
            caller("bob", Some("bob")),
        ] {
            assert!(names(catalogue.models(Some(&refused)).await).is_empty());
            assert!(catalogue.model(Some(&refused), OWN_NAME).await.is_none());
        }
        assert!(catalogue.models(None).await.is_empty());
    }

    #[tokio::test]
    async fn a_refused_key_and_a_provider_that_is_off_are_gone_from_the_list_and_not_callable() {
        let r = rig(&all_on()).await;
        r.own
            .dir
            .set_state("alice", OwnProvider::Openai, 1, KeyState::Refused)
            .await
            .unwrap();
        let (_, list) = r.get("/openai/v1/models", "alice").await;
        assert!(ids(&list).iter().all(|id| !id.starts_with("own.")));
        assert_eq!(r.call("alice", OWN_NAME).await.0, 404);
        // The deployment switched the provider off: a stored, ready key is off with it.
        let off = rig(&[OwnProvider::Anthropic, OwnProvider::Mistral]).await;
        let (_, list) = off.get("/openai/v1/models", "alice").await;
        assert!(
            ids(&list).iter().all(|id| !id.starts_with("own.")),
            "{list}"
        );
        assert_eq!(
            off.get("/openai/v1/models/own.openai.gpt-4.1", "alice")
                .await
                .0,
            404
        );
        assert_eq!(off.call("alice", OWN_NAME).await.0, 404);
        let status = off.keys.status("alice").await.unwrap();
        // Status leaves it out: "no news", never `refused` (that is the provider's own refusal of a key).
        assert!(status.is_empty(), "{status:?}");
        // `forget` still reaches it: an erasure never depends on what is switched on.
        off.keys.forget("alice", "openai").await.unwrap();
        assert!(
            off.own
                .dir
                .get("alice", OwnProvider::Openai)
                .await
                .unwrap()
                .is_none()
        );
    }

    /// A store that does not answer is a 503 on a call and on a read of the name, never a 404; a list shows the platform's models.
    #[tokio::test]
    async fn a_store_that_does_not_answer_is_a_503_never_a_missing_key() {
        let r = rig(&all_on()).await;
        r.own.dir.set_down(true);
        let (status, body) = r.call("alice", OWN_NAME).await;
        assert_eq!(
            (status, body["error"]["code"].as_str()),
            (503, Some("own_key_unavailable"))
        );
        for path in [
            "/openai/v1/models/own.openai.gpt-4.1",
            "/anthropic/v1/models/own.openai.gpt-4.1",
        ] {
            let (status, body) = r.get(path, "alice").await;
            assert_eq!(
                (status, body["error"]["code"].as_str()),
                (503, Some("own_key_unavailable")),
                "{path}"
            );
        }
        let (status, list) = r.get("/openai/v1/models", "alice").await;
        assert_eq!(status, 200);
        assert!(ids(&list).iter().all(|id| !id.starts_with("own.")));
        // Counting the input tokens of an own model is a call too: a store that does not answer is a 503, never a 404.
        let device = r.world.device_of("alice", "phone").await;
        let path = "/openai/v1/responses/input_tokens";
        let data = serde_json::to_vec(&json!({"model": OWN_NAME, "input": "hi"})).unwrap();
        let signed = r
            .agent
            .signed_body("POST", path, "application/json", &data, NOW + 60);
        let (status, body) = answer(with(
            r.world.post_signed(path, &signed),
            &prompt(&device, NOW - 30),
        ))
        .await;
        assert_eq!(
            (status, body["error"]["code"].as_str()),
            (503, Some("own_key_unavailable")),
            "{body}"
        );
        assert_eq!(
            r.call("alice", "m-json").await.0,
            200,
            "the platform's models are untouched"
        );
    }
}

/// A signed body through the real verifier: a CBOR payload of a check and of a cap is read as the signer wrote it; a signed JSON
/// payload is refused; a body that was changed after it was signed is refused before a handler reads it.
#[tokio::test]
async fn signed_put_bodies_go_through_the_real_verifier() {
    use tower::ServiceExt as _;
    let mut shared = None;
    let world = world_built(None, Limits::default(), |options| {
        shared = options.signed_agents.clone();
    })
    .await;
    let own = own_common::world().await;
    own.vault
        .put(
            own_common::VID,
            adam_gateway::own_keys::OwnProvider::Openai,
            1,
            "k",
        )
        .await;
    own.stub
        .say(own_common::Script::ok(json!([{"id": "gpt-4.1"}])))
        .await;
    let router = adam_gateway::own_keys::internal::router(own.keys.clone(), shared.unwrap());
    let leaf = world
        .workload("orchestrator:ns/sa", "ns/sa", "orchestrator")
        .await;
    let cbor = |value: &Value| {
        let mut out = Vec::new();
        ciborium::into_writer(value, &mut out).unwrap();
        out
    };
    let put = |path: &str, content_type: &str, data: &[u8]| {
        let signed = leaf.signed_body("PUT", path, content_type, data, NOW + 60);
        let mut request = axum::http::Request::builder()
            .method("PUT")
            .uri(path)
            .header("content-type", &signed.content_type);
        if let Some(header) = &signed.header {
            request = request.header("stream-header", header);
        }
        request
            .body(axum::body::Body::from(signed.body.clone()))
            .unwrap()
    };
    let check = "/internal/own-keys/person-1/openai";
    let body = cbor(&json!({"vaultId": own_common::VID, "version": 1, "dailyTokens": 40}));
    let response = router
        .clone()
        .oneshot(put(check, "application/cbor", &body))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let entry = adam_gateway::own_keys::directory::OwnKeyDirectory::get(
        own.dir.as_ref(),
        "person-1",
        adam_gateway::own_keys::OwnProvider::Openai,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(entry.cap, Some(40), "the signed payload was read");
    let cap = "/internal/own-keys/person-1/openai/cap";
    let response = router
        .clone()
        .oneshot(put(
            cap,
            "application/cbor",
            &cbor(&json!({"dailyTokens": 7})),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    // A signed JSON payload is refused.
    let response = router
        .clone()
        .oneshot(put(cap, "application/json", br#"{"dailyTokens": 9}"#))
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    // A body changed after it was signed does not reach a handler.
    let mut changed = put(cap, "application/cbor", &cbor(&json!({"dailyTokens": 1})));
    let tampered = {
        let (parts, body) = changed.into_parts();
        let mut bytes = axum::body::to_bytes(body, 1 << 16).await.unwrap().to_vec();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        changed = axum::http::Request::from_parts(parts, axum::body::Body::from(bytes));
        changed
    };
    let response = router.clone().oneshot(tampered).await.unwrap();
    assert_eq!(response.status(), 401);
    assert_eq!(
        adam_gateway::own_keys::directory::OwnKeyDirectory::get(
            own.dir.as_ref(),
            "person-1",
            adam_gateway::own_keys::OwnProvider::Openai
        )
        .await
        .unwrap()
        .unwrap()
        .cap,
        Some(7)
    );
}

/// The signed path's own refusals reach the internal API's caller as themselves, through the real verifier: a key over its rate
/// limit is a 429, a body over the limit a 413, a media type that is not the signed wire's a 415, and none of them a 401.
#[tokio::test]
async fn the_signed_paths_own_refusals_are_not_a_401_on_the_internal_api() {
    use tower::ServiceExt as _;
    let mut shared = None;
    let world = world_built(
        None,
        Limits {
            key_requests: 2,
            ..Limits::default()
        },
        |options| {
            shared = options.signed_agents.clone();
        },
    )
    .await;
    let own = own_common::world().await;
    let router = adam_gateway::own_keys::internal::router(own.keys.clone(), shared.unwrap());
    let leaf = world
        .workload("orchestrator:ns/sa", "ns/sa", "orchestrator")
        .await;
    let class = |response: axum::http::Response<axum::body::Body>| async move {
        let status = response.status().as_u16();
        let body = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .unwrap();
        let class = ciborium::from_reader::<Value, _>(body.as_ref())
            .ok()
            .and_then(|v| v["class"].as_str().map(str::to_owned));
        (status, class)
    };
    let path = "/internal/own-keys/person-1";

    // A body over the limit: a signed octet-stream of more than the path's limit.
    let big = vec![b'x'; (1 << 20) + 64];
    let signed = leaf.signed_body(
        "PUT",
        "/internal/own-keys/person-1/openai/cap",
        "application/octet-stream",
        &big,
        NOW + 60,
    );
    let request = axum::http::Request::builder()
        .method("PUT")
        .uri("/internal/own-keys/person-1/openai/cap")
        .header("content-type", &signed.content_type)
        .body(axum::body::Body::from(signed.body.clone()))
        .unwrap();
    assert_eq!(
        class(router.clone().oneshot(request).await.unwrap()).await,
        (413, Some("too_large".to_owned()))
    );

    // A media type that is not the signed wire's.
    let request = axum::http::Request::builder()
        .method("PUT")
        .uri("/internal/own-keys/person-1/openai/cap")
        .header("content-type", "application/vnd.another.cose+cbor-seq; v=2")
        .body(axum::body::Body::from(b"x".to_vec()))
        .unwrap();
    assert_eq!(
        class(router.clone().oneshot(request).await.unwrap()).await,
        (415, Some("unsupported_media_type".to_owned()))
    );

    // The key's own limit: two requests in the window, the third is refused as such. The first two were used above.
    let again = |n: u64| {
        let mut request = internal_request(&leaf, AUDIENCE, "GET", path, b"");
        let _ = n;
        *request.method_mut() = axum::http::Method::GET;
        request
    };
    let mut seen = Vec::new();
    for n in 0..3 {
        seen.push(class(router.clone().oneshot(again(n)).await.unwrap()).await);
    }
    assert!(
        seen.contains(&(429, Some("rate_limited".to_owned()))),
        "{seen:?}"
    );
    assert!(
        seen.iter().all(|(status, _)| *status != 401),
        "a refusal that is not the signature's is never a 401: {seen:?}"
    );
}

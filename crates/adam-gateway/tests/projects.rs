//! Shared projects (ADR-AG-0013, proposed): the project's owner pays for what a member sends, only by a statement the owner's
//! own device signed, up to the limits it names. Whatever is wrong, the sender is never charged instead.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use adam_billing::{BudgetMonth, Call, ErrorClass, FakeBilling, MemberSpend};
use adam_gateway::budget::BudgetMode;
use adam_gateway::budget_treasury::TreasuryBudget;
use adam_gateway::debit::{DebitQueue, DebitSettings, DebitingSink};
use adam_gateway::in_flight::InFlight;
use adam_gateway::project::access::{Access, AccessQuestion};
use adam_gateway::project::budget::{ProjectBudget, ProjectLedger};
use adam_gateway::project::pledge::{Pledge, USE_PLEDGE};
use adam_gateway::signed_agents::{SignedAgents, SignedAgentsSettings};
use adam_gateway::store::MemoryResponseStore;
use adam_gateway::telemetry::Pipelines;
use adam_gateway::testkit::{FakeProjectAccess, MemoryInFlight, MemoryUsageSink};
use adam_request_verify::cbor::{bytes, encode, int, text};
use adam_request_verify::cose::{Key, USE_PROMPT, aad, sha256, to_be_signed};
use adam_request_verify::sign::{Signer, prompt_binding, seal};
use adam_request_verify::testkit::{FixedClock, MemoryStore};
use adam_request_verify::verify::{Limits, Verifier};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ciborium::Value as Cbor;
use common::{Harness, Options, start};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, Ed25519KeyPair, KeyPair};
use serde_json::{Value, json};
use tower::ServiceExt as _;

const NOW: i64 = 1_900_000_000;
const AUDIENCE: &str = "gateway";
const PROMPT_AUDIENCE: &str = "https://api.example.invalid";
const PATH: &str = "/openai/v1/responses";
const PROJECT: &str = "00000000-0000-4000-8000-000000000001";
const OWNER_PERSON: &str = "00000000-0000-4000-8000-0000000000a1";
const HEIR_PERSON: &str = "00000000-0000-4000-8000-0000000000a2";
const THREAD: &str = "thread-0001";
const MEMBER: &str = "acc_member";
const OWNER: &str = "acc_owner";
const HEIR: &str = "acc_heir";

/// A person's device: its prompt key, which also signs a pledge.
struct Device {
    signer: Signer,
    pair: EcdsaKeyPair,
}

/// What a pledge says; a test changes one thing at a time.
#[derive(Clone)]
struct Terms {
    owner_person: &'static str,
    revision: i64,
    monthly: i64,
    person: i64,
    purpose: i64,
    audience: &'static str,
    signed_at: i64,
}

const TERMS: Terms = Terms {
    owner_person: OWNER_PERSON,
    revision: NOW,
    monthly: 5_000_000,
    person: 0,
    purpose: USE_PLEDGE,
    audience: PROMPT_AUDIENCE,
    signed_at: NOW,
};

impl Device {
    fn pledge(&self, terms: &Terms) -> String {
        let payload = vec![
            text("project-pledge/v1"),
            text(PROJECT),
            text(terms.owner_person),
            int(terms.revision),
            int(terms.monthly),
            int(terms.person),
            text("EXA"),
        ];
        self.sign(terms, Cbor::Array(payload))
    }

    /// `payload` in the envelope of a pledge.
    fn sign(&self, terms: &Terms, payload: Cbor) -> String {
        let payload = encode(&payload).unwrap();
        let prot = encode(&Cbor::Map(vec![
            (int(4), bytes(&self.signer.kid)),
            (
                int(15),
                Cbor::Map(vec![
                    (int(6), int(terms.signed_at)),
                    (int(7), bytes(&[7; 8])),
                ]),
            ),
        ]))
        .unwrap();
        let context = aad(terms.purpose, -9, vec![text(terms.audience)]);
        let signature = self
            .pair
            .sign(
                &SystemRandom::new(),
                &to_be_signed(&prot, &context, &payload),
            )
            .unwrap();
        let message = Cbor::Array(vec![
            bytes(&prot),
            Cbor::Map(vec![]),
            bytes(&payload),
            bytes(signature.as_ref()),
        ]);
        URL_SAFE_NO_PAD.encode(encode(&message).unwrap())
    }
}

struct World {
    harness: Harness,
    keys: Arc<MemoryStore>,
    idp: Ed25519KeyPair,
    agent: Signer,
    member: Device,
    owner: Device,
    access: Arc<FakeProjectAccess>,
    billing: Arc<FakeBilling>,
    log: Arc<MemoryUsageSink>,
    queue: DebitQueue,
    ledger: ProjectLedger,
    signed: Arc<SignedAgents>,
    slots: Arc<MemoryInFlight>,
}

/// The identity provider's record of a device's prompt key, for the person `sub`.
async fn device(keys: &MemoryStore, idp: &Ed25519KeyPair, sub: &str, kind: &str) -> Device {
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
    let pair =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng).unwrap();
    let kid: [u8; 8] = sha256(pair.public_key().as_ref())[..8].try_into().unwrap();
    let signer = Signer::from_pkcs8(false, pkcs8.as_ref(), kid);
    let record = signer.prompt_record(sub, "device-1", kind, NOW - 100, NOW + 10_000);
    keys.put(&signer.kid, &seal(idp, &signer.kid, &record))
        .await;
    Device { signer, pair }
}

async fn world() -> World {
    world_with(true, 8).await
}

async fn world_with(projects_on: bool, project_max: u64) -> World {
    let rng = SystemRandom::new();
    let idp =
        Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref()).unwrap();
    let keys = MemoryStore::new();
    let clock = FixedClock::at(NOW);
    let verifier = Verifier::new(
        keys.clone(),
        keys.clone(),
        keys.clone(),
        clock.clone(),
        Key {
            ed25519: true,
            public: idp.public_key().as_ref().to_vec(),
        },
        Limits::default(),
    );
    let access = FakeProjectAccess::new();
    let mut signed = SignedAgents::new(
        verifier,
        SignedAgentsSettings {
            audience: AUDIENCE.to_owned(),
            prompt_audience: PROMPT_AUDIENCE.to_owned(),
            max_age_secs: 86_400,
            max_body: 1 << 20,
            verify_timeout: Duration::from_secs(2),
            any_agent_workloads: vec![],
        },
    );
    if projects_on {
        signed = signed.with_projects(access.clone());
    }
    let signed = Arc::new(signed);
    let billing = Arc::new(FakeBilling::new());
    let ledger = ProjectLedger::new(billing.clone(), signed.clone(), "svc-gateway");
    let timeout = Duration::from_secs(5);
    let person = Arc::new(TreasuryBudget::new(billing.clone(), timeout));
    let queue = DebitQueue::spawn(
        billing.clone(),
        DebitSettings::default(),
        Pipelines::without_export("test").telemetry(),
    );
    let log = Arc::new(MemoryUsageSink::default());
    let slots = MemoryInFlight::new();
    let agent = Signer::generate(true);
    let record = agent.record("workload", "chat", "agent", NOW - 100, NOW + 10_000);
    keys.put(&agent.kid, &seal(&idp, &agent.kid, &record)).await;
    let harness = start(Options {
        signed_agents: Some(signed.clone()),
        budget: Some((
            BudgetMode::Enforce,
            Arc::new(ProjectBudget::new(person, ledger.clone(), timeout)),
        )),
        usage: Some(Arc::new(DebitingSink::new(log.clone(), queue.clone()))),
        responses: Some(Arc::new(MemoryResponseStore::new(Duration::from_secs(600)))),
        in_flight: Some(InFlight::new(4, slots.clone(), clock).with_project_max(project_max)),
        ..Options::default()
    })
    .await;
    let world = World {
        member: device(&keys, &idp, MEMBER, "desktop").await,
        owner: device(&keys, &idp, OWNER, "phone").await,
        harness,
        keys,
        idp,
        agent,
        access,
        billing,
        log,
        queue,
        ledger,
        signed,
        slots,
    };
    world
        .grant(OWNER_PERSON, OWNER, Some(world.owner.pledge(&TERMS)))
        .await;
    world
}

impl World {
    /// The orchestrator's answer for the member in the project's chat.
    async fn grant(&self, owner_person: &str, owner: &str, statement: Option<String>) {
        self.access
            .answer(
                AccessQuestion {
                    project: PROJECT.to_owned(),
                    thread: THREAD.to_owned(),
                    subject: MEMBER.to_owned(),
                },
                Some(Access {
                    owner_person: owner_person.to_owned(),
                    owner_subject: owner.to_owned(),
                    statement,
                }),
            )
            .await;
    }

    /// A call of the agent for a message the member signed in `thread`.
    fn call(&self, method: &str, path: &str, body: &[u8], thread: &str) -> reqwest::RequestBuilder {
        let binding = prompt_binding("chat", &sha256(b"\"hi\""), "msg-1", &sha256(b"{}"), thread);
        let method_ = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        self.harness
            .client
            .request(method_, format!("{}{path}", self.harness.base))
            .header(
                "request-signature",
                self.agent
                    .request_signature(AUDIENCE, method, path, None, body, NOW),
            )
            .header("content-type", "application/json")
            .header(
                "prompt-user-signature",
                self.member
                    .signer
                    .prompt_envelope(PROMPT_AUDIENCE, &sha256(&binding), NOW),
            )
            .header("prompt-binding", URL_SAFE_NO_PAD.encode(binding))
            .body(body.to_vec())
    }

    fn ask(&self) -> reqwest::RequestBuilder {
        let body = serde_json::to_vec(&json!({"model": "m-json", "input": "hi"})).unwrap();
        self.call("POST", PATH, &body, THREAD)
    }

    /// The same for the project: the statement only says which one.
    fn ask_in_project(&self) -> reqwest::RequestBuilder {
        self.ask()
            .header("project-pledge", self.owner.pledge(&TERMS))
    }

    /// `request` is refused, the provider is not called, and nobody is charged: not the owner, and above all not the sender.
    async fn assert_nobody_pays(&self, request: reqwest::RequestBuilder, status: u16, code: &str) {
        let calls = self.harness.stub.seen.lock().await.len();
        assert_eq!(answer(request).await, (status, code.to_owned()));
        assert_eq!(
            self.harness.stub.seen.lock().await.len(),
            calls,
            "the provider was called"
        );
        self.queue.flush().await;
        assert!(self.billing.recorded().await.is_empty(), "{code}");
        assert!(
            !self
                .billing
                .calls()
                .await
                .iter()
                .any(|call| matches!(call, Call::Allowed(..))),
            "the sender's own account was asked"
        );
    }
}

/// The status and the gateway's own code ("" for a success).
async fn answer(request: reqwest::RequestBuilder) -> (u16, String) {
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    if status < 400 {
        return (status, String::new());
    }
    let body = response.bytes().await.unwrap();
    let mut reader = body.as_ref();
    let _head: Cbor = ciborium::from_reader(&mut reader).unwrap();
    let error: Value = ciborium::from_reader(&mut reader).unwrap();
    let code = error["details"]["error_code"].as_str().unwrap().to_owned();
    (status, code)
}

#[tokio::test]
async fn the_owner_pays_for_a_members_message_and_the_ledger_knows_who_sent_it() {
    let world = world().await;
    assert_eq!(answer(world.ask_in_project()).await.0, 200);
    assert_eq!(answer(world.ask_in_project()).await.0, 200);

    // The record is the owner's, says who sent it, and does not say in which chat.
    let events = world.log.wait_for(2).await;
    for event in &events {
        assert_eq!(event.account_id, OWNER);
        let project = event.project.as_ref().unwrap();
        assert_eq!(project.member_id, MEMBER);
        assert_eq!(project.project_id, PROJECT);
        assert_eq!((&event.thread_id, &event.message_id), (&None, &None));
    }
    world.queue.flush().await;
    let recorded = world.billing.recorded().await;
    assert_eq!(recorded.len(), 6);
    for event in recorded {
        assert_eq!(
            (event.owner.as_str(), event.member.as_str()),
            (OWNER, MEMBER)
        );
        let budget = event.budget.unwrap();
        assert_eq!(
            (budget.budget.as_str(), budget.currency.as_str()),
            (PROJECT, "EXA")
        );
    }

    // The ledger learned the terms once, from the owner, with the statement's digest.
    let terms = world.billing.budget(PROJECT).await.unwrap();
    assert_eq!((terms.owner.as_str(), terms.revision), (OWNER, NOW));
    assert_eq!(
        (terms.cap_micros, terms.member_cap_micros),
        (5_000_000, None)
    );
    let statement = Pledge::parse(&world.owner.pledge(&TERMS)).unwrap();
    assert_eq!(terms.reference.len(), 64);
    assert_eq!(statement.revision, terms.revision);
    let calls = world.billing.calls().await;
    let set = calls
        .iter()
        .filter(|c| matches!(c, Call::SetBudget(..)))
        .count();
    assert_eq!(set, 1);
    // It is set under the gateway's own name: the ledger takes a budget from no person.
    assert!(
        calls.iter().any(|c| matches!(c,
        Call::SetBudget(_, Some(stamp)) if stamp.owner == OWNER && stamp.subject == "svc-gateway"))
    );
    // It is asked as the member, for the owner.
    assert!(calls.iter().any(|c| matches!(c,
        Call::BudgetAllowed(q, Some(stamp)) if q.member == MEMBER && stamp.owner == OWNER && stamp.subject == MEMBER)));
    assert!(calls.iter().any(|c| matches!(c,
        Call::RecordUsage(_, Some(stamp)) if stamp.owner == OWNER && stamp.subject == MEMBER)));
    assert_eq!(world.access.asked().await, 2, "asked on every call");
}

#[tokio::test]
async fn a_message_outside_a_project_still_counts_for_its_sender() {
    let world = world().await;
    world
        .billing
        .set_allowed(MEMBER, None, adam_billing::Allowed::Yes)
        .await;
    assert_eq!(answer(world.ask()).await.0, 200);
    let event = &world.log.wait_for(1).await[0];
    assert_eq!(event.account_id, MEMBER);
    assert_eq!(event.project, None);
    assert_eq!(event.thread_id.as_deref(), Some(THREAD));
    world.queue.flush().await;
    assert!(
        world
            .billing
            .recorded()
            .await
            .iter()
            .all(|e| e.owner == MEMBER && e.member == MEMBER && e.budget.is_none())
    );
    assert_eq!(world.access.asked().await, 0);
}

#[tokio::test]
async fn a_person_or_a_chat_that_is_not_of_the_project_is_refused() {
    let world = world().await;
    let body = serde_json::to_vec(&json!({"model": "m-json", "input": "hi"})).unwrap();
    let statement = world.owner.pledge(&TERMS);
    let elsewhere = world
        .call("POST", PATH, &body, "a-private-thread")
        .header("project-pledge", &statement);
    world
        .assert_nobody_pays(elsewhere, 403, "project_refused")
        .await;
    // A person who left stops at the very next call.
    world
        .access
        .answer(
            AccessQuestion {
                project: PROJECT.to_owned(),
                thread: THREAD.to_owned(),
                subject: MEMBER.to_owned(),
            },
            None,
        )
        .await;
    world
        .assert_nobody_pays(world.ask_in_project(), 403, "project_refused")
        .await;
}

#[tokio::test]
async fn a_header_that_cannot_be_read_is_a_refusal_and_never_the_senders_own_call() {
    let world = world().await;
    let good = world.owner.pledge(&TERMS);
    for bad in ["", "x", &good[1..], &"A".repeat(2000)] {
        let request = world.ask().header("project-pledge", bad);
        world
            .assert_nobody_pays(request, 403, "project_refused")
            .await;
    }
    let twice = world.ask_in_project().header("project-pledge", &good);
    world
        .assert_nobody_pays(twice, 403, "project_refused")
        .await;
}

#[tokio::test]
async fn with_projects_off_a_project_call_is_refused() {
    let world = world_with(false, 8).await;
    world
        .assert_nobody_pays(world.ask_in_project(), 403, "project_refused")
        .await;
}

/// The edge's callers have no signed prompt, so nobody says who sent the message: the header alone must not make it their own call.
#[tokio::test]
async fn a_project_call_outside_the_signed_path_is_refused_with_the_path_on_or_off() {
    let world = world().await;
    let off = start(Options::default()).await;
    let statement = world.owner.pledge(&TERMS);
    for harness in [&world.harness, &off] {
        for path in [
            PATH,
            "/openai/v1/chat/completions",
            "/openai/v1/audio/speech",
            "/anthropic/v1/messages",
        ] {
            let response = harness
                .post(path, &json!({"model": "m-json", "input": "hi"}))
                .header("project-pledge", &statement)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), 403, "{path}");
            let body: Value = response.json().await.unwrap();
            assert_eq!(body["error"]["code"], "project_refused", "{path}");
        }
        assert!(harness.stub.seen.lock().await.is_empty());
    }
    world.queue.flush().await;
    assert!(world.billing.recorded().await.is_empty());
    assert_eq!(world.access.asked().await, 0);
}

#[tokio::test]
async fn no_answer_from_the_orchestrator_or_the_ledger_is_a_503() {
    let world = world().await;
    world.access.set_down(true);
    world
        .assert_nobody_pays(world.ask_in_project(), 503, "project_unavailable")
        .await;
    world.access.set_down(false);
    *world.billing.failure.lock().await = Some(ErrorClass::Unavailable);
    world
        .assert_nobody_pays(world.ask_in_project(), 503, "budget_unavailable")
        .await;
}

#[tokio::test]
async fn an_owner_who_did_not_sign_or_ended_it_does_not_pay() {
    let world = world().await;
    let ended = world.owner.pledge(&Terms {
        monthly: 0,
        ..TERMS
    });
    for statement in [None, Some(ended)] {
        world.grant(OWNER_PERSON, OWNER, statement).await;
        world
            .assert_nobody_pays(world.ask_in_project(), 402, "project_pledge_required")
            .await;
    }
}

/// The orchestrator says who owns a project. It cannot say who pays: whatever it answers, the payer signed.
#[tokio::test]
async fn the_orchestrator_alone_cannot_make_anybody_pay() {
    let world = world().await;
    let webhook = device(&world.keys, &world.idp, OWNER, "webhook").await;
    let forger = device(&world.keys, &world.idp, "acc_forger", "phone").await;
    let mut cut = URL_SAFE_NO_PAD.decode(world.owner.pledge(&TERMS)).unwrap();
    *cut.last_mut().unwrap() ^= 1;
    let cases = [
        // Another account named as the owner of a statement the owner did sign.
        ("acc_victim", world.owner.pledge(&TERMS)),
        // The owner named, with a statement somebody else signed.
        (OWNER, forger.pledge(&TERMS)),
        // A signature that does not hold.
        (OWNER, URL_SAFE_NO_PAD.encode(cut)),
        // The owner's signature, made for something else: a prompt, or another audience.
        (
            OWNER,
            world.owner.pledge(&Terms {
                purpose: USE_PROMPT,
                ..TERMS
            }),
        ),
        (
            OWNER,
            world.owner.pledge(&Terms {
                audience: "https://other.example.invalid",
                ..TERMS
            }),
        ),
        // One dated ahead of the clock: its revision would refuse every later statement of the project.
        (
            OWNER,
            world.owner.pledge(&Terms {
                revision: NOW * 2,
                signed_at: NOW * 2,
                ..TERMS
            }),
        ),
        // A key that signs for messages from elsewhere, not a device of the owner's.
        (OWNER, webhook.pledge(&TERMS)),
    ];
    for (index, (owner, statement)) in cases.into_iter().enumerate() {
        world.grant(OWNER_PERSON, owner, Some(statement)).await;
        world
            .assert_nobody_pays(world.ask_in_project(), 402, "project_pledge_required")
            .await;
        assert!(
            world.billing.budget(PROJECT).await.is_none(),
            "case {index}"
        );
    }
    // A statement in which another person of the project is the owner is not this owner's.
    let other = world.owner.pledge(&Terms {
        owner_person: HEIR_PERSON,
        ..TERMS
    });
    world.grant(OWNER_PERSON, OWNER, Some(other)).await;
    world
        .assert_nobody_pays(world.ask_in_project(), 403, "project_refused")
        .await;
}

#[tokio::test]
async fn a_reached_limit_stops_the_next_call_and_a_higher_one_lets_it_on() {
    let world = world().await;
    assert_eq!(answer(world.ask_in_project()).await.0, 200);
    let before = world.harness.stub.seen.lock().await.len();
    for (check, code) in [
        ("budget_cap", "project_limit_reached"),
        ("budget_member_cap", "project_person_limit_reached"),
        ("balance", "project_owner_exhausted"),
        ("debt_limit", "project_owner_exhausted"),
        ("a_word_of_tomorrow", "project_owner_exhausted"),
    ] {
        world.billing.refuse_budget(PROJECT, Some(check)).await;
        assert_eq!(
            answer(world.ask_in_project()).await,
            (402, code.to_owned()),
            "{check}"
        );
    }
    assert_eq!(world.harness.stub.seen.lock().await.len(), before);
    // The owner signs a higher limit. The waiting run still carries the old statement, and the new one counts.
    let raised = world.owner.pledge(&Terms {
        revision: NOW + 60,
        monthly: 9_000_000,
        person: 1_000_000,
        ..TERMS
    });
    world.grant(OWNER_PERSON, OWNER, Some(raised)).await;
    world.billing.refuse_budget(PROJECT, None).await;
    assert_eq!(answer(world.ask_in_project()).await.0, 200);
    let terms = world.billing.budget(PROJECT).await.unwrap();
    assert_eq!(
        (terms.revision, terms.cap_micros, terms.member_cap_micros),
        (NOW + 60, 9_000_000, Some(1_000_000))
    );
    // An orchestrator that comes back with the old one finds the ledger ahead of it.
    world
        .grant(OWNER_PERSON, OWNER, Some(world.owner.pledge(&TERMS)))
        .await;
    assert_eq!(
        answer(world.ask_in_project()).await,
        (503, "budget_unavailable".to_owned())
    );
}

#[tokio::test]
async fn after_a_hand_over_the_new_owner_pays_and_the_former_one_never_again() {
    let world = world().await;
    assert_eq!(answer(world.ask_in_project()).await.0, 200);
    let heir = device(&world.keys, &world.idp, HEIR, "web").await;
    // The project changed hands and the new owner has not signed yet: the former owner's statement does not count.
    world
        .grant(HEIR_PERSON, HEIR, Some(world.owner.pledge(&TERMS)))
        .await;
    assert_eq!(
        answer(world.ask_in_project()).await,
        (403, "project_refused".to_owned())
    );
    let accepted = heir.pledge(&Terms {
        owner_person: HEIR_PERSON,
        revision: NOW + 1,
        ..TERMS
    });
    world.grant(HEIR_PERSON, HEIR, Some(accepted)).await;
    assert_eq!(answer(world.ask_in_project()).await.0, 200);
    let events = world.log.wait_for(2).await;
    assert_eq!(events[0].account_id, OWNER);
    assert_eq!(events[1].account_id, HEIR);
    assert_eq!(world.billing.budget(PROJECT).await.unwrap().owner, HEIR);
}

#[tokio::test]
async fn what_the_gateway_keeps_for_a_project_is_not_found_outside_it() {
    let world = world().await;
    world
        .billing
        .set_allowed(MEMBER, None, adam_billing::Allowed::Yes)
        .await;
    let made: Value = world
        .ask_in_project()
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = made["id"].as_str().unwrap();
    let path = format!("{PATH}/{id}");
    let read = || world.call("GET", &path, b"", THREAD);
    let statement = world.owner.pledge(&TERMS);
    assert_eq!(
        answer(read().header("project-pledge", &statement)).await.0,
        200
    );
    assert_eq!(answer(read()).await, (404, "response_not_found".to_owned()));
}

#[tokio::test]
async fn a_projects_calls_at_once_are_capped_over_all_its_members() {
    let world = world_with(true, 2).await;
    for slot in ["a", "b"] {
        world
            .slots
            .plant(&format!("project:{PROJECT}"), slot, NOW + 60)
            .await;
    }
    world
        .assert_nobody_pays(world.ask_in_project(), 429, "project_too_many_in_flight")
        .await;
    // The person's own slot went back with the refusal.
    tokio::time::timeout(Duration::from_secs(5), async {
        while world.slots.held(MEMBER, NOW).await > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the slot is given back");
}

#[tokio::test]
async fn a_socket_cannot_be_opened_for_a_project() {
    let world = world().await;
    for path in ["/openai/v1/responses", "/speech/v1/stream"] {
        let request = world
            .call("GET", path, b"", THREAD)
            .header("project-pledge", world.owner.pledge(&TERMS))
            .header("connection", "upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==");
        assert_eq!(
            answer(request).await,
            (403, "project_refused".to_owned()),
            "{path}"
        );
    }
}

fn internal(world: &World) -> axum::Router {
    adam_gateway::project::internal::router(world.ledger.clone(), world.signed.clone())
}

async fn orchestrator(world: &World) -> Signer {
    let leaf = Signer::generate(true);
    let record = leaf.record("sa", "ns/sa", "orchestrator", NOW - 100, NOW + 10_000);
    world
        .keys
        .put(&leaf.kid, &seal(&world.idp, &leaf.kid, &record))
        .await;
    leaf
}

/// One call to the internal API: its status and its answer.
async fn internally(
    world: &World,
    signer: &Signer,
    method: &str,
    path: &str,
    query: Option<&str>,
    body: &Value,
) -> (u16, Value) {
    let mut data = Vec::new();
    if !body.is_null() {
        ciborium::into_writer(body, &mut data).unwrap();
    }
    let uri = query.map_or_else(|| path.to_owned(), |q| format!("{path}?{q}"));
    let mut request = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header(
            "request-signature",
            signer.request_signature(AUDIENCE, method, path, query, &data, NOW),
        );
    if !data.is_empty() {
        request = request.header("content-type", "application/cbor");
    }
    let response = internal(world)
        .oneshot(request.body(axum::body::Body::from(data)).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = axum::body::to_bytes(response.into_body(), 1 << 16)
        .await
        .unwrap();
    (
        status,
        ciborium::from_reader(body.as_ref()).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn a_statement_sent_ahead_is_checked_and_kept_in_the_ledger() {
    let world = world().await;
    let leaf = orchestrator(&world).await;
    let path = format!("/internal/projects/{PROJECT}/pledge");
    let put = async |statement: String, owner: &str| {
        let body = json!({"statement": statement, "ownerSubject": owner});
        let (status, answer) = internally(&world, &leaf, "PUT", &path, None, &body).await;
        (status, answer["class"].as_str().unwrap_or("").to_owned())
    };
    let class = |status: u16, class: &str| (status, class.to_owned());
    let good = world.owner.pledge(&TERMS);
    assert_eq!(
        put(good.clone(), "acc_victim").await,
        class(422, "pledge_refused")
    );
    assert!(world.billing.budget(PROJECT).await.is_none());
    assert_eq!(put(good.clone(), OWNER).await, class(204, ""));
    assert_eq!(put(good.clone(), OWNER).await, class(204, ""), "a repeat");
    let newer = world.owner.pledge(&Terms {
        revision: NOW + 5,
        ..TERMS
    });
    assert_eq!(put(newer, OWNER).await, class(204, ""));
    assert_eq!(put(good, OWNER).await, class(409, "stale_revision"));
    assert_eq!(
        put("nothing".to_owned(), OWNER).await,
        class(400, "bad_request")
    );
    *world.billing.failure.lock().await = Some(ErrorClass::Unavailable);
    let last = world.owner.pledge(&Terms {
        revision: NOW + 9,
        ..TERMS
    });
    assert_eq!(put(last, OWNER).await, class(503, "ledger_unavailable"));
}

#[tokio::test]
async fn the_statement_must_be_of_the_project_in_the_path_and_the_caller_the_orchestrator() {
    let world = world().await;
    let leaf = orchestrator(&world).await;
    let body = json!({"statement": world.owner.pledge(&TERMS), "ownerSubject": OWNER});
    let other = format!("/internal/projects/{OWNER_PERSON}/pledge");
    assert_eq!(
        internally(&world, &leaf, "PUT", &other, None, &body)
            .await
            .0,
        400
    );
    let path = format!("/internal/projects/{PROJECT}/pledge");
    assert_eq!(
        internally(&world, &world.agent, "PUT", &path, None, &body)
            .await
            .0,
        403,
        "an agent's workload"
    );
    assert!(world.billing.budget(PROJECT).await.is_none());
}

#[tokio::test]
async fn a_months_spend_is_told_per_person() {
    let world = world().await;
    let leaf = orchestrator(&world).await;
    world
        .billing
        .set_budget_usage(
            BudgetMonth {
                budget: PROJECT.to_owned(),
                owner: OWNER.to_owned(),
                currency: "EXA".to_owned(),
                year: 2026,
                month: 12,
            },
            vec![MemberSpend {
                member: MEMBER.to_owned(),
                amount_micros: 42,
            }],
        )
        .await;
    let path = format!("/internal/projects/{PROJECT}/usage");
    let good = format!("ownerSubject={OWNER}&currency=EXA&month=2026-12");
    assert_eq!(
        internally(&world, &leaf, "GET", &path, Some(&good), &Value::Null).await,
        (
            200,
            json!({"people": [{"subject": MEMBER, "amountMicros": 42}]})
        )
    );
    for bad in ["2026-13", "2026-1", "26-12", "2026-+1", "2026"] {
        let query = format!("ownerSubject={OWNER}&currency=EXA&month={bad}");
        let (status, _) = internally(&world, &leaf, "GET", &path, Some(&query), &Value::Null).await;
        assert_eq!(status, 400, "{bad}");
    }
}

#[tokio::test]
async fn a_statement_reads_only_in_its_one_form() {
    let world = world().await;
    let fields = |change: Option<(usize, Cbor)>| {
        let mut fields = vec![
            text("project-pledge/v1"),
            text(PROJECT),
            text(OWNER_PERSON),
            int(NOW),
            int(5_000_000),
            int(7),
            text("EXA"),
        ];
        if let Some((at, value)) = change {
            fields[at] = value;
        }
        Cbor::Array(fields)
    };
    let read = |payload: Cbor| Pledge::parse(&world.owner.sign(&TERMS, payload));
    let good = read(fields(None)).unwrap();
    assert_eq!(good.project, PROJECT);
    assert_eq!(good.owner_person, OWNER_PERSON);
    assert_eq!(
        (good.revision, good.monthly_limit, good.person_limit),
        (NOW, 5_000_000, Some(7))
    );
    assert_eq!(good.currency, "EXA");
    // A minute ahead of its own time is the most a revision may be.
    assert!(read(fields(Some((3, int(NOW + 60))))).is_some());
    for (at, value) in [
        (0, text("project-pledge/v2")),
        (1, text(&PROJECT.replace('-', ""))),
        (1, text("0000000A-0000-4000-8000-000000000001")),
        (2, text("someone")),
        (3, int(0)),
        (3, int(-1)),
        (3, int(NOW + 61)),
        (3, text("1")),
        (4, int(-1)),
        (5, int(-1)),
        (6, text("exa")),
        (6, text("EXAM")),
        (6, text("EX\u{c9}")),
    ] {
        assert!(
            read(fields(Some((at, value.clone())))).is_none(),
            "{at} {value:?}"
        );
    }
    let mut long = fields(None);
    long.as_array_mut().unwrap().push(int(1));
    assert!(read(long).is_none(), "one more field");
}

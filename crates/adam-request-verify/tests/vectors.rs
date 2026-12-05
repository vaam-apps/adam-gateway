//! The edge against ADR-0033's and ADR-0034's vectors (`docs/adr/vectors/cose-signatures`): the request signatures of
//! `calls.json` and the sealed records of `records.json`; and against the vectors of the signed body wire, `forms.json`
//! (copied from the stream codec's repository): both forms, every refused case, through [`Verifier::admit`].
//!
//! Cases about a chain, a person's ownership of a run or a statement are not the edge's (the chain is checked once by
//! the identity provider when it seals a record, and the edge stamps the signer and leaves "whose run" to the service); each skipped
//! case is named below with its reason.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use adam_request_verify::cose::Key;
use adam_request_verify::error::Reason;
use adam_request_verify::ports::{CredentialStore, KeyHit, ReplayStore, Window};
use adam_request_verify::record::KeyRecord;
use adam_request_verify::sign::seal;
use adam_request_verify::testkit::{FixedClock, MemoryStore};
use adam_request_verify::verify::{Limits, Plan, Policy, ReqView, Verifier};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::Value as J;

const API_AUD: &str = "https://api.test.invalid";

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/adr/vectors/cose-signatures")
}

fn load(name: &str) -> J {
    serde_json::from_str(&std::fs::read_to_string(dir().join(name)).expect("vector file"))
        .expect("json")
}

fn unb64(s: &str) -> Vec<u8> {
    URL_SAFE_NO_PAD.decode(s).expect("base64url")
}

fn unhex(s: &str) -> Vec<u8> {
    hex::decode(s).expect("hex")
}

fn idp() -> Key {
    Key {
        ed25519: true,
        public: unhex(load("assertions.json")["idp_public_key"].as_str().unwrap()),
    }
}

async fn store() -> Arc<MemoryStore> {
    let store = MemoryStore::new();
    for r in load("records.json")["records"].as_array().unwrap() {
        store
            .put(
                &unhex(r["kid"].as_str().unwrap()),
                &unb64(r["sealed"].as_str().unwrap()),
            )
            .await;
    }
    store
}

/// What the edge answers for one case of `calls.json`: `Ok` when it lets the request through.
async fn decide(case: &J) -> Result<(), Reason> {
    let store = store().await;
    let ctx = &case["context"];
    let now = ctx["now"].as_i64().unwrap();
    for s in ctx["seen"].as_array().unwrap() {
        if s["kind"] == "request" {
            let id = [
                unb64(s["id"].as_str().unwrap()),
                unb64(s["nonce"].as_str().unwrap()),
            ]
            .concat();
            let _ = store
                .claim(
                    &id,
                    Duration::from_secs(60),
                    "x",
                    KeyHit {
                        kid: b"x",
                        window: Window::at(0, 60),
                    },
                )
                .await
                .unwrap();
        }
    }
    let verifier = Verifier::new(
        store.clone(),
        store.clone(),
        store,
        FixedClock::at(now),
        idp(),
        Limits::default(),
    );
    let req = &case["request"];
    let body = req["body"].as_str().unwrap_or("").as_bytes();
    let signature = case["headers"]["Request-Signature"].as_str().unwrap();
    let query = req["query"].as_str();
    let view = ReqView {
        addr: None,
        method: req["method"].as_str().unwrap(),
        path: req["path"].as_str().unwrap(),
        query,
        request_signature: Some(signature),
        stream_header: None,
        content_type: None,
        has_body: !body.is_empty(),
        content_length: Some(body.len() as u64),
    };
    let policy = Policy {
        audience: API_AUD,
        max_body: 1 << 20,
        max_stream: 64 << 20,
    };
    match verifier.admit(&view, &policy).await? {
        Plan::Done(_) => Ok(()),
        Plan::Buffer(p) => p.finish(&verifier, body).await.map(|_| ()),
        Plan::Stream(_) | Plan::Message(_) => panic!("a request signature is not a signed body"),
    }
}

/// The cases that are about something the edge does not decide, and why.
const NOT_THE_EDGES: [(&str, &str); 4] = [
    (
        "Q9",
        "whose run it is: the service decides from the stamped identity",
    ),
    (
        "Q11",
        "a leaf with two purposes: the identity provider refuses to seal it, and the vectors' sealed record is of the honest leaf",
    ),
    (
        "Q12",
        "the grammar before the purpose moved into the SAN: the identity provider refuses to seal it, so there is no record",
    ),
    ("S9", "covered by the strict decoder below under another id"),
];

#[tokio::test]
async fn every_request_signature_case_gets_its_answer() {
    let calls = load("calls.json");
    let mut run = 0;
    for case in calls["cases"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        if case["headers"].get("Request-Signature").is_none()
            || NOT_THE_EDGES.iter().any(|(n, _)| *n == id)
        {
            continue;
        }
        let got = decide(case).await;
        match case["expect"]["result"].as_str().unwrap() {
            "allow" => assert_eq!(got, Ok(()), "{id}: {}", case["description"]),
            _ => {
                let want = case["expect"]["reason"].as_str().unwrap();
                assert_eq!(
                    got.map_err(Reason::as_str),
                    Err(want),
                    "{id}: {}",
                    case["description"]
                );
            }
        }
        run += 1;
    }
    assert!(run >= 25, "the vectors held {run} request cases");
}

#[tokio::test]
async fn s9_is_malformed_too() {
    // the entries of the protected header in the other order, signed validly: not deterministic CBOR
    let calls = load("calls.json");
    let case = calls["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "S9")
        .unwrap();
    assert_eq!(decide(case).await, Err(Reason::Malformed));
}

#[tokio::test]
async fn a_revoked_kid_or_person_is_refused_at_once() {
    let calls = load("calls.json");
    let case = calls["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "Q1")
        .unwrap();
    let store = store().await;
    let now = case["context"]["now"].as_i64().unwrap();
    let verifier = Verifier::new(
        store.clone(),
        store.clone(),
        store.clone(),
        FixedClock::at(now),
        idp(),
        Limits::default(),
    );
    let req = &case["request"];
    let body = req["body"].as_str().unwrap().as_bytes();
    let view = ReqView {
        addr: None,
        method: req["method"].as_str().unwrap(),
        path: req["path"].as_str().unwrap(),
        query: req["query"].as_str(),
        request_signature: case["headers"]["Request-Signature"].as_str(),
        stream_header: None,
        content_type: None,
        has_body: true,
        content_length: Some(body.len() as u64),
    };
    let policy = Policy {
        audience: API_AUD,
        max_body: 1 << 20,
        max_stream: 64 << 20,
    };
    // the person is blocked: said in the claim's round trip
    store.deny_sub("test-person-alice").await;
    let result = match verifier.admit(&view, &policy).await {
        Ok(Plan::Buffer(p)) => p.finish(&verifier, body).await.map(|_| ()),
        Ok(_) => Ok(()),
        Err(r) => Err(r),
    };
    assert_eq!(result, Err(Reason::Revoked));
}

// ---- the signed body wire ----------------------------------------------------------------------

/// The request every case of `forms.json` is signed for.
const FORMS_METHOD: &str = "PUT";
const FORMS_PATH: &str = "/upload/golden";

/// What the verifier does with one case of `forms.json`, from a fresh store (no case spends another's nonce): the headers
/// (`Stream-Header` for a stream, nothing for a single message), then the body as the plan says, in `piece`-byte reads.
async fn run_case(forms: &J, case: &J, piece: usize, now: i64) -> Result<Vec<u8>, Reason> {
    let key = &forms["keys"][case["alg"].as_str().unwrap()];
    let kid = unhex(key["kid"].as_str().unwrap());
    let public = unhex(key["public"].as_str().unwrap());
    let rng = SystemRandom::new();
    let idp =
        Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref()).unwrap();
    let record = KeyRecord {
        key: Key {
            ed25519: case["alg"] == "ed25519",
            public,
        },
        sub: "forms-person".into(),
        device: "forms-device".into(),
        kind: "agent".into(),
        purpose: 3,
        issuer_class: 2,
        not_before: 0,
        not_after: now + 100_000,
    };
    let store = MemoryStore::new();
    store.put(&kid, &seal(&idp, &kid, &record)).await;
    let verifier = Verifier::new(
        store.clone(),
        store.clone(),
        store,
        FixedClock::at(now),
        Key {
            ed25519: true,
            public: idp.public_key().as_ref().to_vec(),
        },
        Limits::default(),
    );
    let body = unb64(case["body"].as_str().unwrap());
    let header = case["stream_header"].as_str();
    let view = ReqView {
        method: FORMS_METHOD,
        addr: None,
        path: FORMS_PATH,
        query: None,
        request_signature: None,
        stream_header: header,
        content_type: case["media_type"].as_str(),
        has_body: true,
        content_length: Some(body.len() as u64),
    };
    let policy = Policy {
        audience: API_AUD,
        max_body: 64 << 20,
        max_stream: 64 << 20,
    };
    match verifier.admit(&view, &policy).await? {
        Plan::Stream(plan) => {
            assert_eq!(case["form"], "stream", "{}", case["id"]);
            let mut stream = plan.body;
            let mut out = Vec::new();
            for part in body.chunks(piece.max(1)) {
                for chunk in stream.push(part)? {
                    out.extend(chunk);
                }
            }
            stream.finish()?;
            Ok(out)
        }
        Plan::Message(pending) => {
            assert_eq!(case["form"], "message", "{}", case["id"]);
            let signed = pending.finish(&verifier, &body).await?;
            assert_eq!(signed.identity.sub, "forms-person");
            Ok(signed.body)
        }
        Plan::Done(_) | Plan::Buffer(_) => {
            panic!("{}: a signed body is a stream or a message", case["id"])
        }
    }
}

#[tokio::test]
async fn every_case_of_forms_json_gets_its_answer_however_the_body_arrives() {
    let forms = load("forms.json");
    let now = forms["now"].as_i64().unwrap();
    let (mut honest, mut refused) = (0, 0);
    for case in forms["cases"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        // the whole body, a byte at a time, and in odd pieces: a chunk may be cut anywhere
        for piece in [usize::MAX, 1, 7, 33] {
            let got = run_case(&forms, case, piece, now).await;
            if let Some(want) = case.get("data") {
                let got =
                    got.unwrap_or_else(|e| panic!("{id} in {piece}-byte reads: {}", e.as_str()));
                assert_eq!(
                    got,
                    unb64(want.as_str().unwrap()),
                    "{id} in {piece}-byte reads"
                );
            } else {
                assert_eq!(
                    got.map_err(Reason::as_str),
                    Err(case["expect"].as_str().unwrap()),
                    "{id} in {piece}-byte reads"
                );
            }
        }
        if case.get("data").is_some() {
            honest += 1;
        } else {
            refused += 1;
        }
    }
    assert!(
        honest >= 14 && refused >= 20,
        "{honest} honest and {refused} refused cases"
    );
}

#[tokio::test]
async fn the_forms_vectors_name_the_new_refusals() {
    // the three reasons this wire adds are all exercised by the file, and each has its label and class of 415
    let forms = load("forms.json");
    let wanted: std::collections::HashSet<&str> = forms["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["expect"].as_str())
        .collect();
    for reason in [
        Reason::UnsupportedMediaType,
        Reason::ConfigMismatch,
        Reason::MissingConfig,
    ] {
        assert!(wanted.contains(reason.as_str()), "{}", reason.as_str());
    }
}

#[tokio::test]
async fn a_published_key_is_refused_even_when_it_is_sealed() {
    // Q1's signer is a vector key: anyone with repository access holds it, and the vectors' seal key too
    let calls = load("calls.json");
    let case = calls["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "Q1")
        .unwrap();
    let store = store().await;
    let now = case["context"]["now"].as_i64().unwrap();
    let published: Vec<Vec<u8>> = {
        let mut keys = Vec::new();
        for r in load("records.json")["records"].as_array().unwrap() {
            let kid = unhex(r["kid"].as_str().unwrap());
            let sealed = store.lookup(&kid).await.unwrap().sealed.unwrap();
            keys.push(
                adam_request_verify::record::open(&kid, &sealed, &idp())
                    .unwrap()
                    .key
                    .public,
            );
        }
        keys
    };
    let verifier = Verifier::new(
        store.clone(),
        store.clone(),
        store,
        FixedClock::at(now),
        idp(),
        Limits::default(),
    )
    .with_refused_keys(published);
    let req = &case["request"];
    let view = ReqView {
        addr: None,
        method: req["method"].as_str().unwrap(),
        path: req["path"].as_str().unwrap(),
        query: req["query"].as_str(),
        request_signature: case["headers"]["Request-Signature"].as_str(),
        stream_header: None,
        content_type: None,
        has_body: false,
        content_length: None,
    };
    let policy = Policy {
        audience: API_AUD,
        max_body: 1 << 20,
        max_stream: 64 << 20,
    };
    assert_eq!(
        verifier.admit(&view, &policy).await.err(),
        Some(Reason::UnknownKey)
    );
}

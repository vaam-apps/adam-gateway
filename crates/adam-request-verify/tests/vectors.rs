//! The edge against ADR-0033's and ADR-0034's vectors (`docs/adr/vectors/cose-signatures`): the request signatures of
//! `calls.json`, the sealed records of `records.json` and the signed streams of `streams.json`.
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
use adam_request_verify::stream::{Expect, HeaderItem, StreamBody};
use adam_request_verify::testkit::{FixedClock, MemoryStore};
use adam_request_verify::verify::{Limits, Plan, Policy, ReqView, Verifier};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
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
        Plan::Stream(_) => panic!("a request signature is not a stream"),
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

// ---- streams -----------------------------------------------------------------------------------

struct Streams {
    s: J,
    key: Key,
}

async fn streams() -> Streams {
    let s = load("streams.json");
    let store = store().await;
    let kid = unhex(s["kid"].as_str().unwrap());
    let sealed = store.lookup(&kid).await.unwrap().sealed.unwrap();
    let record = adam_request_verify::record::open(&kid, &sealed, &idp()).unwrap();
    Streams { s, key: record.key }
}

/// The edge's whole stream path over the bytes of a vector, fed in `piece`-byte pieces.
fn run(
    st: &Streams,
    media: &str,
    header: &[u8],
    stream: &[u8],
    now: i64,
    piece: usize,
) -> Result<Vec<u8>, Reason> {
    let item = HeaderItem::parse(header)?;
    let hdr = item.verify(
        &st.key,
        &Expect {
            media_type: media,
            method: "PUT",
            path: "/upload/golden",
            now,
            max_lifetime: 900,
            max_total: 64 << 20,
        },
    )?;
    let mut body = StreamBody::new(hdr, st.key.clone(), header.to_vec(), 64 << 20);
    let mut out = Vec::new();
    for part in stream.chunks(piece) {
        for c in body.push(part)? {
            out.extend(c);
        }
    }
    body.finish()?;
    Ok(out)
}

#[tokio::test]
async fn the_honest_streams_verify_however_they_arrive() {
    let st = streams().await;
    let now = st.s["now"].as_i64().unwrap();
    for name in ["honest", "empty", "events", "single"] {
        let media = st.s[name]["media_type"].as_str().unwrap();
        let stream = unb64(st.s[name]["stream"].as_str().unwrap());
        let header = unb64(st.s["stream_headers"][name].as_str().unwrap());
        // the whole, a byte at a time, and in odd pieces: a chunk may be cut anywhere
        for piece in [stream.len().max(1), 1, 7, 33] {
            let got = run(&st, media, &header, &stream, now, piece)
                .unwrap_or_else(|e| panic!("{name} in {piece}-byte pieces: {}", e.as_str()));
            let want = match name {
                "events" => st.s[name]["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|e| e.as_str().unwrap())
                    .collect::<String>()
                    .into_bytes(),
                _ => unb64(st.s[name]["body"].as_str().unwrap_or("")),
            };
            assert_eq!(got, want, "{name} in {piece}-byte pieces");
        }
    }
}

#[tokio::test]
async fn the_refused_streams_are_refused_with_their_reasons() {
    let st = streams().await;
    let now = st.s["now"].as_i64().unwrap();
    let media = st.s["honest"]["media_type"].as_str().unwrap();
    for n in st.s["negatives"].as_array().unwrap() {
        let stream = unb64(n["stream"].as_str().unwrap());
        let header = unb64(n["stream_header"].as_str().unwrap());
        for piece in [stream.len().max(1), 5] {
            let got = run(&st, media, &header, &stream, now, piece);
            assert_eq!(
                got.map_err(Reason::as_str),
                Err(n["expect"].as_str().unwrap()),
                "{} in {piece}-byte pieces",
                n["id"]
            );
        }
    }
}

#[tokio::test]
async fn a_stream_is_refused_for_its_media_type_and_its_time() {
    let st = streams().await;
    let now = st.s["now"].as_i64().unwrap();
    let media = st.s["single"]["media_type"].as_str().unwrap();
    let stream = unb64(st.s["single"]["stream"].as_str().unwrap());
    let header = unb64(st.s["stream_headers"]["single"].as_str().unwrap());
    // the media type must agree with the signed header
    assert_eq!(
        run(
            &st,
            &media.replace("single", "sig"),
            &header,
            &stream,
            now,
            64
        ),
        Err(Reason::Malformed)
    );
    // past `exp`
    assert_eq!(
        run(&st, media, &header, &stream, now + 601, 64),
        Err(Reason::Expired)
    );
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

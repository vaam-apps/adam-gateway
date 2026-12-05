//! The signed body wire, `application/vnd.another.cose+cbor-seq; v=1`, through the decision: a body of at most 4096 bytes is a
//! single message with no `Stream-Header`, a larger one a stream with it, and nothing of the wire before it is read. The
//! vectors of both forms are in `tests/vectors.rs`; this file is what the decision adds around them.

use adam_request_verify::cose::Key;
use adam_request_verify::error::Reason;
use adam_request_verify::sign::{MESSAGE_MAX, STREAM_CHUNK, SignedBody, Signer, seal};
use adam_request_verify::testkit::{FixedClock, MemoryStore};
use adam_request_verify::verify::{
    Limits, MAX_MESSAGE_WIRE, Plan, Policy, ReqView, Verifier, is_signed_body,
};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};

const NOW: i64 = 1_800_000_000;
const PATH: &str = "/openai/v1/responses";
const JSON: &str = "application/json";
const OLD_TYPE: &str =
    "application/vnd.another.cose-stream+cbor-seq; v=1; chunk=32; alg=-19; kind=bytes; mode=sig";

struct World {
    verifier: Verifier,
    signer: Signer,
}

async fn world(ed25519: bool) -> World {
    let idp = Ed25519KeyPair::from_pkcs8(
        Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .unwrap()
            .as_ref(),
    )
    .unwrap();
    let signer = Signer::generate(ed25519);
    let store = MemoryStore::new();
    let record = signer.record("person", "device", "agent", NOW - 100, NOW + 10_000);
    store
        .put(&signer.kid, &seal(&idp, &signer.kid, &record))
        .await;
    let verifier = Verifier::new(
        store.clone(),
        store.clone(),
        store,
        FixedClock::at(NOW),
        Key {
            ed25519: true,
            public: idp.public_key().as_ref().to_vec(),
        },
        Limits::default(),
    );
    World { verifier, signer }
}

fn policy() -> Policy<'static> {
    Policy {
        audience: "gateway",
        max_body: 1 << 20,
        max_stream: 1 << 20,
    }
}

/// What the decision answers for a signed body as the headers and the body arrive, and the content it lets through.
async fn decide(
    w: &World,
    header: Option<&str>,
    content_type: &str,
    body: &[u8],
    declared: Option<u64>,
) -> Result<(String, Vec<u8>), Reason> {
    let view = ReqView {
        method: "POST",
        addr: None,
        path: PATH,
        query: None,
        request_signature: None,
        stream_header: header,
        content_type: Some(content_type),
        has_body: !body.is_empty(),
        content_length: declared.or(Some(body.len() as u64)),
    };
    match w.verifier.admit(&view, &policy()).await? {
        Plan::Message(pending) => {
            let m = pending.finish(&w.verifier, body).await?;
            assert_eq!(m.identity.sub, "person");
            assert_eq!(m.identity.kind, "agent");
            Ok((m.content_type, m.body))
        }
        Plan::Stream(plan) => {
            let mut stream = plan.body;
            let mut out = Vec::new();
            for part in body.chunks(1000) {
                for chunk in stream.push(part)? {
                    out.extend(chunk);
                }
            }
            stream.finish()?;
            Ok((plan.content_type, out))
        }
        Plan::Done(_) | Plan::Buffer(_) => panic!("a signed body is a stream or a message"),
    }
}

async fn send(w: &World, signed: &SignedBody) -> Result<(String, Vec<u8>), Reason> {
    decide(
        w,
        signed.header.as_deref(),
        &signed.content_type,
        &signed.body,
        None,
    )
    .await
}

fn data(len: usize) -> Vec<u8> {
    (0..len).map(|i| u8::try_from(i % 251).unwrap()).collect()
}

#[tokio::test]
async fn a_body_up_to_the_threshold_is_a_single_message_and_a_larger_one_a_stream() {
    for ed25519 in [true, false] {
        let w = world(ed25519).await;
        for (len, stream) in [
            (0, false),
            (40, false),
            (MESSAGE_MAX, false),
            (MESSAGE_MAX + 1, true),
            (3 * STREAM_CHUNK + 5, true),
        ] {
            let body = data(len);
            let signed = w.signer.signed_body("POST", PATH, JSON, &body, NOW + 60);
            assert_eq!(signed.header.is_some(), stream, "{len} bytes");
            assert_eq!(
                signed.content_type,
                "application/vnd.another.cose+cbor-seq; v=1"
            );
            if len == 0 {
                // a body that is no bytes still has its message; the transport says there is a body to read
                assert!(!signed.body.is_empty());
            }
            let got = send(&w, &signed).await;
            assert_eq!(
                got,
                Ok((JSON.to_owned(), body)),
                "{len} bytes, ed25519: {ed25519}"
            );
        }
    }
}

#[tokio::test]
async fn a_message_or_a_stream_is_spent_once() {
    let w = world(true).await;
    for len in [10, MESSAGE_MAX + 10] {
        let signed = w
            .signer
            .signed_body("POST", PATH, JSON, &data(len), NOW + 60);
        assert!(send(&w, &signed).await.is_ok());
        assert_eq!(send(&w, &signed).await, Err(Reason::Replayed));
    }
}

#[tokio::test]
async fn another_wire_is_a_415_before_anything_is_read() {
    let w = world(true).await;
    let message = w.signer.message("POST", PATH, JSON, b"{}", NOW + 60);
    let stream = w
        .signer
        .stream("POST", PATH, JSON, &data(100), 32, NOW + 60);
    for media in [
        // the wire before it, with and without a `Stream-Header`
        OLD_TYPE,
        "application/vnd.another.cose-stream+cbor-seq",
        // an unknown version, a version that is no number, and no version at all (the codec ignores other names)
        "application/vnd.another.cose+cbor-seq; v=2",
        "application/vnd.another.cose+cbor-seq; v=x",
        "application/vnd.another.cose+cbor-seq",
    ] {
        assert_eq!(
            decide(&w, None, media, &message.body, None).await,
            Err(Reason::UnsupportedMediaType),
            "{media}"
        );
        assert_eq!(
            decide(&w, stream.header.as_deref(), media, &stream.body, None).await,
            Err(Reason::UnsupportedMediaType),
            "{media}"
        );
    }
}

#[tokio::test]
async fn the_family_of_the_media_type_is_a_signed_body_and_nothing_else_is() {
    for yes in [
        "application/vnd.another.cose+cbor-seq; v=1",
        "Application/Vnd.Another.Cose+cbor-seq;v=1",
        "application/vnd.another.cose-stream+cbor-seq; v=1",
        " application/vnd.another.cose+cbor-seq",
    ] {
        assert!(is_signed_body(Some(yes)), "{yes}");
    }
    for no in [
        "application/json",
        "application/cbor-seq",
        "application/vnd.another.coze",
        "application/vnd.cratestack.compact+cbor",
        "",
    ] {
        assert!(!is_signed_body(Some(no)), "{no}");
    }
    assert!(!is_signed_body(None));
    // a plain body with no credential is still `missing`, never a message
    let w = world(true).await;
    assert_eq!(
        decide(&w, None, JSON, b"{}", None).await,
        Err(Reason::Missing)
    );
}

#[tokio::test]
async fn the_forms_are_not_mixed_up() {
    let w = world(true).await;
    let message = w.signer.message("POST", PATH, JSON, b"{}", NOW + 60);
    let stream = w
        .signer
        .stream("POST", PATH, JSON, &data(100), 32, NOW + 60);
    let media = &message.content_type;
    // a stream's body with no `Stream-Header` has no signed head to decide on
    assert_eq!(
        decide(&w, None, media, &stream.body, None).await,
        Err(Reason::Malformed)
    );
    // a single message has no header, and never travels in one
    let in_header = URL_SAFE.encode(&message.body);
    assert_eq!(
        decide(&w, Some(&in_header), media, &message.body, None).await,
        Err(Reason::Malformed)
    );
    // a message with no body to read
    assert_eq!(
        decide(&w, None, media, b"", None).await,
        Err(Reason::Malformed)
    );
    // a `Request-Signature` beside a `Stream-Header` is two credentials
    let view = ReqView {
        method: "POST",
        addr: None,
        path: PATH,
        query: None,
        request_signature: Some("x"),
        stream_header: stream.header.as_deref(),
        content_type: Some(media),
        has_body: true,
        content_length: None,
    };
    assert_eq!(
        w.verifier.admit(&view, &policy()).await.err(),
        Some(Reason::Malformed)
    );
}

#[tokio::test]
async fn a_message_is_read_up_to_its_bound_only() {
    let w = world(true).await;
    let message = w.signer.message("POST", PATH, JSON, b"{}", NOW + 60);
    // the length the client declares, and the bytes that really come
    assert_eq!(
        decide(
            &w,
            None,
            &message.content_type,
            &message.body,
            Some(MAX_MESSAGE_WIRE + 1)
        )
        .await,
        Err(Reason::TooLarge)
    );
    let long = vec![0u8; usize::try_from(MAX_MESSAGE_WIRE).unwrap() + 1];
    assert_eq!(
        decide(&w, None, &message.content_type, &long, Some(10)).await,
        Err(Reason::TooLarge)
    );
}

#[tokio::test]
async fn a_message_that_names_a_shorter_body_than_it_holds_is_refused() {
    // `message` signs a configuration that says at most 4096 bytes: a longer body is signed and refused all the same
    let w = world(true).await;
    let signed = w
        .signer
        .message("POST", PATH, JSON, &data(MESSAGE_MAX + 1), NOW + 60);
    assert_eq!(send(&w, &signed).await, Err(Reason::Oversize));
}

#[tokio::test]
async fn a_message_is_for_its_method_and_path() {
    let w = world(true).await;
    let signed = w.signer.message("POST", "/other", JSON, b"{}", NOW + 60);
    assert_eq!(send(&w, &signed).await, Err(Reason::Malformed));
    let late = w.signer.message("POST", PATH, JSON, b"{}", NOW - 1);
    assert_eq!(send(&w, &late).await, Err(Reason::Expired));
}

#[tokio::test]
async fn a_message_signed_by_an_unknown_key_is_refused() {
    let w = world(true).await;
    let stranger = Signer::generate(true);
    let signed = stranger.message("POST", PATH, JSON, b"{}", NOW + 60);
    assert_eq!(send(&w, &signed).await, Err(Reason::UnknownKey));
}

#[tokio::test]
async fn a_changed_message_does_not_verify() {
    let w = world(true).await;
    let mut signed = w.signer.message("POST", PATH, JSON, b"{\"a\":1}", NOW + 60);
    // the last bytes of the message are the signature
    let at = signed.body.len() - 3;
    signed.body[at] ^= 1;
    assert_eq!(send(&w, &signed).await, Err(Reason::BadSignature));
}

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as URL_SAFE;

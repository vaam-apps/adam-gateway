//! The P-256 (ESP256, `-9`) streams of `docs/adr/vectors/cose-signatures/streams-p256.json` (ADR-0034 B10 as amended by
//! ADR-0072): the committed vectors verify however they arrive, every refusal has its reason, and the generator is a test.
//!
//! The file is never edited by hand. To write it again (the signatures are ECDSA with a random nonce, so every run writes new
//! bytes that verify the same):
//!
//! ```sh
//! cargo test -p adam-cose-stream --test p256_vectors -- --ignored write_the_vectors
//! ```

use adam_cose_stream::cbor::{Next, next_item};
use adam_cose_stream::{
    Alg, Encoded, Error, Expect, HeaderItem, Key, Params, StreamBody, encode_stream,
};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use serde_json::{Value as J, json};

const NOW: i64 = 1_795_000_000;

fn dir() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/adr/vectors/cose-signatures")
}

fn load(name: &str) -> J {
    serde_json::from_str(&std::fs::read_to_string(dir().join(name)).unwrap()).unwrap()
}

fn unb64(s: &str) -> Vec<u8> {
    URL_SAFE_NO_PAD.decode(s).unwrap()
}

fn b64u(b: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(b)
}

fn kid_of(stem: &str) -> [u8; 8] {
    let records = load("records.json");
    let hex = records["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["stem"] == stem)
        .unwrap()["kid"]
        .as_str()
        .unwrap()
        .to_owned();
    hex::decode(hex).unwrap().try_into().unwrap()
}

/// The test-only P-256 request key of the vectors, and its public half as a sealed record holds it.
fn p256() -> (EcdsaKeyPair, Key) {
    let pem =
        std::fs::read_to_string(dir().join("keys/request-p256.test-only.key.pem")).expect("key");
    let body: String = pem
        .lines()
        .filter(|l| !l.starts_with('-') && !l.starts_with("TEST"))
        .collect();
    let pair = EcdsaKeyPair::from_pkcs8(
        &ECDSA_P256_SHA256_FIXED_SIGNING,
        &STANDARD.decode(body).unwrap(),
        &SystemRandom::new(),
    )
    .expect("a P-256 key");
    let key = Key {
        ed25519: false,
        public: pair.public_key().as_ref().to_vec(),
    };
    (pair, key)
}

fn encode(pair: &EcdsaKeyPair, alg: Alg, seed: u8, chunk: Option<usize>, data: &[u8]) -> Encoded {
    let rng = SystemRandom::new();
    encode_stream(
        &|m| pair.sign(&rng, m).expect("signing").as_ref().to_vec(),
        kid_of("request-p256"),
        [seed; 16],
        [seed + 1; 16],
        &Params {
            alg,
            method: "PUT",
            path: "/upload/golden",
            content_type: "application/octet-stream",
            exp: NOW + 600,
            chunk,
        },
        data,
    )
}

fn run(
    key: &Key,
    media: &str,
    header: &[u8],
    stream: &[u8],
    piece: usize,
) -> Result<Vec<u8>, Error> {
    let hdr = HeaderItem::parse(header)?.verify(
        key,
        &Expect {
            media_type: media,
            method: "PUT",
            path: "/upload/golden",
            now: NOW,
            max_lifetime: 900,
            max_total: 64 << 20,
        },
    )?;
    let mut body = StreamBody::new(hdr, key.clone(), header.to_vec(), 64 << 20);
    let mut out = Vec::new();
    for part in stream.chunks(piece) {
        for c in body.push(part)? {
            out.extend(c);
        }
    }
    body.finish()?;
    Ok(out)
}

/// The items of a CBOR sequence, as byte ranges.
fn items(stream: &[u8]) -> Vec<&[u8]> {
    let (mut out, mut at) = (Vec::new(), 0);
    while at < stream.len() {
        let Next::Item(_, used) = next_item(&stream[at..]) else {
            panic!("a whole stream")
        };
        out.push(&stream[at..at + used]);
        at += used;
    }
    out
}

fn body() -> Vec<u8> {
    (0..70u32).map(|i| ((i * 3 + 1) & 255) as u8).collect()
}

#[ignore = "writes the vectors; see the module's comment"]
#[test]
fn write_the_vectors() {
    let (pair, _) = p256();
    let data = body();
    let honest = encode(&pair, Alg::Esp256, 1, Some(32), &data);
    let empty = encode(&pair, Alg::Esp256, 3, Some(32), b"");
    let json_body = br#"{"model":"test-model","content":"hello"}"#;
    let single = encode(&pair, Alg::Esp256, 5, None, json_body);
    let parts = items(&honest.body);
    let other = encode(&pair, Alg::Esp256, 9, Some(32), &data);
    let mut changed = parts.concat();
    let at = parts[0].len() + parts[1].len() - 70;
    changed[at] ^= 1;
    let confused = encode(&pair, Alg::Ed25519, 11, Some(32), &data);
    #[allow(clippy::type_complexity)]
    // a test table: id, stream, header, reason, media type override
    let negatives: Vec<(&str, Vec<u8>, &[u8], &str, Option<String>)> = vec![
        (
            "no_final_item",
            parts[..parts.len() - 1].concat(),
            &honest.header,
            "truncated",
            None,
        ),
        (
            "cut_mid_chunk",
            honest.body[..honest.body.len() - 30].to_vec(),
            &honest.header,
            "truncated",
            None,
        ),
        (
            "reordered",
            [parts[0], parts[2], parts[1], parts[3]].concat(),
            &honest.header,
            "out_of_order",
            None,
        ),
        (
            "missing_chunk",
            [parts[0], parts[1], parts[3]].concat(),
            &honest.header,
            "out_of_order",
            None,
        ),
        (
            "changed_data",
            changed,
            &honest.header,
            "bad_signature",
            None,
        ),
        (
            "header_copy_differs",
            other.body.clone(),
            &honest.header,
            "mismatch",
            None,
        ),
        (
            // the header names Ed25519 (-19) but the key that signed, and the record, are P-256: the key's type decides
            "header_names_ed25519_under_a_p256_key",
            confused.body.clone(),
            &confused.header,
            "malformed",
            Some(confused.media_type.clone()),
        ),
        (
            // the media type says alg=-19 while the signed header says -9
            "media_type_names_the_other_algorithm",
            honest.body.clone(),
            &honest.header,
            "malformed",
            Some(honest.media_type.replace("alg=-9", "alg=-19")),
        ),
    ];
    let doc = json!({
        "test_only": true,
        "description": "Signed streams with a P-256 key (ESP256, COSE alg -9; RFC 9864) in application/vnd.another.cose-stream+cbor-seq (ADR-0034 B10 as amended by ADR-0072). Written by `write_the_vectors` in crates/lib/adam-cose-stream/tests/p256_vectors.rs, never by hand; the signatures are ECDSA with a random nonce, so a new run writes other bytes that verify the same. `honest` has a body of 70 bytes in chunks of 32. Verify with the media type's parameters (a negative may carry its own `media_type`) and the request PUT /upload/golden at `now`.",
        "key": "request-p256",
        "kid": hex::encode(kid_of("request-p256")),
        "now": NOW,
        "honest": {"media_type": honest.media_type, "stream": b64u(&honest.body), "body": b64u(&data)},
        "empty": {"media_type": empty.media_type, "stream": b64u(&empty.body), "body": ""},
        "single": {"media_type": single.media_type, "stream": b64u(&single.body), "body": b64u(json_body)},
        "stream_headers": {"honest": b64u(&honest.header), "empty": b64u(&empty.header), "single": b64u(&single.header)},
        "negatives": negatives.iter().map(|(id, stream, header, expect, media)| {
            let mut n = json!({"id": id, "stream": b64u(stream), "stream_header": b64u(header), "expect": expect});
            if let Some(m) = media { n["media_type"] = json!(m); }
            n
        }).collect::<Vec<_>>(),
    });
    std::fs::write(
        dir().join("streams-p256.json"),
        serde_json::to_string_pretty(&doc).unwrap() + "\n",
    )
    .unwrap();
}

#[test]
fn the_p256_vectors_verify_however_they_arrive() {
    let s = load("streams-p256.json");
    let (_, key) = p256();
    for name in ["honest", "empty", "single"] {
        let media = s[name]["media_type"].as_str().unwrap();
        assert!(media.contains("alg=-9"), "{name}");
        let stream = unb64(s[name]["stream"].as_str().unwrap());
        let header = unb64(s["stream_headers"][name].as_str().unwrap());
        for piece in [stream.len().max(1), 1, 7, 33] {
            let got = run(&key, media, &header, &stream, piece)
                .unwrap_or_else(|e| panic!("{name}/{piece}: {e}"));
            assert_eq!(
                got,
                unb64(s[name]["body"].as_str().unwrap()),
                "{name}/{piece}"
            );
        }
    }
}

#[test]
fn every_refused_p256_stream_has_its_reason() {
    let s = load("streams-p256.json");
    let (_, key) = p256();
    let media = s["honest"]["media_type"].as_str().unwrap();
    let negatives = s["negatives"].as_array().unwrap();
    assert!(negatives.len() >= 8);
    for n in negatives {
        let stream = unb64(n["stream"].as_str().unwrap());
        let header = unb64(n["stream_header"].as_str().unwrap());
        let media = n["media_type"].as_str().unwrap_or(media);
        for piece in [stream.len().max(1), 5] {
            assert_eq!(
                run(&key, media, &header, &stream, piece).map_err(Error::as_str),
                Err(n["expect"].as_str().unwrap()),
                "{}/{piece}",
                n["id"]
            );
        }
    }
}

#[test]
fn a_key_never_verifies_under_the_algorithm_the_message_names() {
    // an Ed25519 record's key given a header that names ESP256, and the reverse
    let (pair, p256_key) = p256();
    let data = body();
    let esp = encode(&pair, Alg::Esp256, 1, Some(32), &data);
    let ed_key = Key {
        ed25519: true,
        public: vec![0; 32],
    };
    assert_eq!(
        run(&ed_key, &esp.media_type, &esp.header, &esp.body, 64),
        Err(Error::Malformed)
    );
    assert_eq!(
        run(&p256_key, &esp.media_type, &esp.header, &esp.body, 64).unwrap(),
        data
    );
}

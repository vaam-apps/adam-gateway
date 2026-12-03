//! `docs/adr/vectors/cose-signatures/streams.json`, through the decoder, and the encoder's round trip.

use adam_cose_stream::{
    Alg, Error, Expect, HeaderItem, Key, Params, StreamBody, encode_stream, sha256,
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::Value as J;

fn load(name: &str) -> J {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/adr/vectors/cose-signatures");
    serde_json::from_str(&std::fs::read_to_string(dir.join(name)).unwrap()).unwrap()
}

fn unb64(s: &str) -> Vec<u8> {
    URL_SAFE_NO_PAD.decode(s).unwrap()
}

/// The public key of the vector's stream signer, from its sealed record (the body of `[record, seal]`).
fn key(s: &J) -> Key {
    let kid = s["kid"].as_str().unwrap();
    let r = load("records.json");
    let rec = r["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["kid"] == kid)
        .unwrap();
    let sealed = unb64(rec["sealed"].as_str().unwrap());
    let ciborium::Value::Array(a) = ciborium::de::from_reader(&sealed[..]).unwrap() else {
        panic!()
    };
    let ciborium::Value::Bytes(body) = &a[0] else {
        panic!()
    };
    let ciborium::Value::Array(f) = ciborium::de::from_reader(&body[..]).unwrap() else {
        panic!()
    };
    let (ciborium::Value::Bool(ed), ciborium::Value::Bytes(public)) = (&f[0], &f[1]) else {
        panic!()
    };
    Key {
        ed25519: *ed,
        public: public.clone(),
    }
}

fn run(
    key: &Key,
    media: &str,
    header: &[u8],
    stream: &[u8],
    now: i64,
    piece: usize,
) -> Result<Vec<u8>, Error> {
    let hdr = HeaderItem::parse(header)?.verify(
        key,
        &Expect {
            media_type: media,
            method: "PUT",
            path: "/upload/golden",
            now,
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

#[test]
fn the_honest_streams_verify_however_they_arrive() {
    let s = load("streams.json");
    let (key, now) = (key(&s), s["now"].as_i64().unwrap());
    for name in ["honest", "empty", "events", "single"] {
        let media = s[name]["media_type"].as_str().unwrap();
        let stream = unb64(s[name]["stream"].as_str().unwrap());
        let header = unb64(s["stream_headers"][name].as_str().unwrap());
        for piece in [stream.len().max(1), 1, 7, 33] {
            let got = run(&key, media, &header, &stream, now, piece)
                .unwrap_or_else(|e| panic!("{name}/{piece}: {e}"));
            let want = if name == "events" {
                s[name]["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|e| e.as_str().unwrap())
                    .collect::<String>()
                    .into_bytes()
            } else {
                unb64(s[name]["body"].as_str().unwrap_or(""))
            };
            assert_eq!(got, want, "{name}/{piece}");
        }
    }
}

#[test]
fn every_refused_stream_has_its_reason() {
    let s = load("streams.json");
    let (key, now) = (key(&s), s["now"].as_i64().unwrap());
    let media = s["honest"]["media_type"].as_str().unwrap();
    let negatives = s["negatives"].as_array().unwrap();
    assert!(negatives.len() >= 10);
    for n in negatives {
        let stream = unb64(n["stream"].as_str().unwrap());
        let header = unb64(n["stream_header"].as_str().unwrap());
        for piece in [stream.len().max(1), 5] {
            let got = run(&key, media, &header, &stream, now, piece);
            assert_eq!(
                got.map_err(Error::as_str),
                Err(n["expect"].as_str().unwrap()),
                "{}/{piece}",
                n["id"]
            );
        }
    }
}

#[test]
fn the_media_type_and_the_time_are_the_headers() {
    let s = load("streams.json");
    let (key, now) = (key(&s), s["now"].as_i64().unwrap());
    let media = s["single"]["media_type"].as_str().unwrap();
    let stream = unb64(s["single"]["stream"].as_str().unwrap());
    let header = unb64(s["stream_headers"]["single"].as_str().unwrap());
    assert_eq!(
        run(
            &key,
            &media.replace("single", "sig"),
            &header,
            &stream,
            now,
            64
        ),
        Err(Error::Malformed)
    );
    assert_eq!(
        run(&key, media, &header, &stream, now + 601, 64),
        Err(Error::Expired)
    );
}

#[test]
fn the_encoder_round_trips_in_both_modes() {
    use ring::signature::{Ed25519KeyPair, KeyPair};
    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
    let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
    let key = Key {
        ed25519: true,
        public: pair.public_key().as_ref().to_vec(),
    };
    let data: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
    for chunk in [None, Some(1024)] {
        let e = encode_stream(
            &|m| pair.sign(m).as_ref().to_vec(),
            [1; 8],
            [2; 16],
            [3; 16],
            &Params {
                alg: Alg::Ed25519,
                method: "PUT",
                path: "/upload/golden",
                content_type: "application/octet-stream",
                exp: 2000,
                chunk,
            },
            &data,
        );
        assert_eq!(
            run(&key, &e.media_type, &e.header, &e.body, 1500, 100).unwrap(),
            data,
            "{chunk:?}"
        );
        assert_eq!(sha256(&data).len(), 32);
    }
}

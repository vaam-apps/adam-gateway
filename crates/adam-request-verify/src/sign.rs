//! The signing side of the wire, for the edge's tests, its provisioning tool and its load generator: the same bytes a client
//! signs. The edge itself never signs anything. The vectors (`docs/adr/vectors/cose-signatures`) are the proof that these bytes
//! are the contract's, not this file's own idea of it.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ciborium::Value;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, Ed25519KeyPair, KeyPair};

use crate::cbor::{bytes, encode, int, text};
use crate::cose::{
    KID_LEN, USE_WS_MESSAGE, USE_WS_TICKET, aad, message_context, request_context, sha256,
    ticket_context, to_be_signed,
};
use crate::record::KeyRecord;

/// A request key.
pub struct Signer {
    pair: Pair,
    /// The key id.
    pub kid: [u8; KID_LEN],
    rng: SystemRandom,
}

enum Pair {
    Ed(Ed25519KeyPair),
    P256(EcdsaKeyPair),
}

/// The longest body [`Signer::signed_body`] signs as a single message, in bytes. A longer one is a stream.
pub const MESSAGE_MAX: usize = 4096;
/// The chunk size of the streams [`Signer::signed_body`] writes, in bytes.
pub const STREAM_CHUNK: usize = 16 * 1024;

/// A signed body, ready to send, in `application/vnd.another.cose+cbor-seq; v=1`.
pub struct SignedBody {
    /// The `Stream-Header` value (item 0 and item 1, base64url): a stream has it, a single message does not.
    pub header: Option<String>,
    /// The `Content-Type`.
    pub content_type: String,
    /// The body: for a stream, items 0 and 1 and then the chunks; for a single message, one `COSE_Sign1`.
    pub body: Vec<u8>,
}

fn rand<const N: usize>(rng: &SystemRandom) -> [u8; N] {
    let mut out = [0u8; N];
    // a system RNG that fails is not one a signer can go on with
    rng.fill(&mut out).expect("the system random source");
    out
}

impl Signer {
    /// A new random key. Ed25519 if `ed25519`, else P-256.
    ///
    /// # Panics
    /// When the system's random source fails.
    #[must_use]
    pub fn generate(ed25519: bool) -> Self {
        let rng = SystemRandom::new();
        let pair = if ed25519 {
            let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("key generation");
            Pair::Ed(Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("generated key"))
        } else {
            let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
                .expect("key generation");
            Pair::P256(
                EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
                    .expect("generated key"),
            )
        };
        let kid = rand::<KID_LEN>(&rng);
        Self { pair, kid, rng }
    }

    /// A key from a PKCS#8 document (as the vectors' `*.key.pem` files hold, base64-decoded), with the `kid` it is known by.
    ///
    /// # Panics
    /// When the document is not a key of the profile.
    #[must_use]
    pub fn from_pkcs8(ed25519: bool, pkcs8: &[u8], kid: [u8; KID_LEN]) -> Self {
        let rng = SystemRandom::new();
        let pair = if ed25519 {
            Pair::Ed(Ed25519KeyPair::from_pkcs8_maybe_unchecked(pkcs8).expect("an Ed25519 key"))
        } else {
            Pair::P256(
                EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8, &rng)
                    .expect("a P-256 key"),
            )
        };
        Self { pair, kid, rng }
    }

    fn public(&self) -> Vec<u8> {
        match &self.pair {
            Pair::Ed(p) => p.public_key().as_ref().to_vec(),
            Pair::P256(p) => p.public_key().as_ref().to_vec(),
        }
    }

    fn sign(&self, msg: &[u8]) -> Vec<u8> {
        match &self.pair {
            Pair::Ed(p) => p.sign(msg).as_ref().to_vec(),
            Pair::P256(p) => p
                .sign(&self.rng, msg)
                .expect("a signature")
                .as_ref()
                .to_vec(),
        }
    }

    /// Whether this is an Ed25519 key.
    #[must_use]
    pub fn is_ed25519(&self) -> bool {
        matches!(self.pair, Pair::Ed(_))
    }

    /// The record the identity provider would seal for this key, as a request key (`purpose` 3).
    #[must_use]
    pub fn record(
        &self,
        sub: &str,
        device: &str,
        kind: &str,
        not_before: i64,
        not_after: i64,
    ) -> KeyRecord {
        KeyRecord {
            key: crate::cose::Key {
                ed25519: self.is_ed25519(),
                public: self.public(),
            },
            sub: sub.to_owned(),
            device: device.to_owned(),
            kind: kind.to_owned(),
            purpose: 3,
            issuer_class: 2,
            not_before,
            not_after,
        }
    }

    /// The record the identity provider would seal for this key as a person's (or a webhook's) prompt key: purpose 1, issued by the
    /// devices' class.
    #[must_use]
    pub fn prompt_record(
        &self,
        sub: &str,
        device: &str,
        kind: &str,
        not_before: i64,
        not_after: i64,
    ) -> KeyRecord {
        KeyRecord {
            purpose: 1,
            issuer_class: 2,
            ..self.record(sub, device, kind, not_before, not_after)
        }
    }

    /// A `Prompt-User-Signature` value (use 2): a `COSE_Sign1` that attaches `p` and names `audience`.
    ///
    /// # Panics
    /// Never in practice: the values are the profile's.
    #[must_use]
    pub fn prompt_envelope(&self, audience: &str, p: &[u8], iat: i64) -> String {
        URL_SAFE_NO_PAD.encode(self.cose_message(2, vec![text(audience)], Some(p), iat))
    }

    /// A `Request-Signature` value (use 4).
    ///
    /// # Panics
    /// Never in practice: the values are the profile's.
    #[must_use]
    pub fn request_signature(
        &self,
        audience: &str,
        method: &str,
        path: &str,
        query: Option<&str>,
        body: &[u8],
        iat: i64,
    ) -> String {
        let nonce = rand::<8>(&self.rng);
        let prot = encode(&Value::Map(vec![
            (int(4), bytes(&self.kid)),
            (
                int(15),
                Value::Map(vec![(int(6), int(iat)), (int(7), bytes(&nonce))]),
            ),
        ]))
        .expect("protected header");
        let alg = if self.is_ed25519() { -19 } else { -9 };
        let ctx = aad(
            4,
            alg,
            request_context(audience, method, path, query, &sha256(body)),
        );
        let sig = self.sign(&to_be_signed(&prot, &ctx, &[]));
        let msg = encode(&Value::Array(vec![
            bytes(&prot),
            Value::Map(Vec::new()),
            Value::Null,
            bytes(&sig),
        ]))
        .expect("message");
        URL_SAFE_NO_PAD.encode(msg)
    }

    fn cose_message(
        &self,
        purpose: i64,
        ctx: Vec<Value>,
        payload: Option<&[u8]>,
        iat: i64,
    ) -> Vec<u8> {
        let nonce = rand::<8>(&self.rng);
        let prot = encode(&Value::Map(vec![
            (int(4), bytes(&self.kid)),
            (
                int(15),
                Value::Map(vec![(int(6), int(iat)), (int(7), bytes(&nonce))]),
            ),
        ]))
        .expect("protected header");
        let alg = if self.is_ed25519() { -19 } else { -9 };
        let sig = self.sign(&to_be_signed(
            &prot,
            &aad(purpose, alg, ctx),
            payload.unwrap_or(&[]),
        ));
        encode(&Value::Array(vec![
            bytes(&prot),
            Value::Map(Vec::new()),
            payload.map_or(Value::Null, bytes),
            bytes(&sig),
        ]))
        .expect("message")
    }

    /// The bytes of a WebSocket ticket (use 5): what goes, as base64url, in `Sec-WebSocket-Protocol` beside `another.v1`.
    /// `exp` is also how long the connection may last.
    ///
    /// # Panics
    /// Never in practice: the values are the profile's.
    #[must_use]
    pub fn ws_ticket_bytes(
        &self,
        audience: &str,
        path: &str,
        origin: Option<&str>,
        exp: i64,
        iat: i64,
    ) -> Vec<u8> {
        let payload = encode(&int(exp)).expect("exp");
        self.cose_message(
            USE_WS_TICKET,
            ticket_context(audience, path, origin),
            Some(&payload),
            iat,
        )
    }

    /// A WebSocket ticket as the header's token.
    #[must_use]
    pub fn ws_ticket(
        &self,
        audience: &str,
        path: &str,
        origin: Option<&str>,
        exp: i64,
        iat: i64,
    ) -> String {
        URL_SAFE_NO_PAD.encode(self.ws_ticket_bytes(audience, path, origin, exp, iat))
    }

    /// One client message of a connection (use 6): the frame to send as one binary WebSocket message. `connection` is
    /// [`crate::cose::connection_id`] of the ticket's bytes; `seq` starts at 0.
    ///
    /// # Panics
    /// Never in practice: the values are the profile's.
    #[must_use]
    pub fn ws_message(&self, connection: &[u8], seq: u64, payload: &[u8], iat: i64) -> Vec<u8> {
        self.cose_message(
            USE_WS_MESSAGE,
            message_context(connection, seq),
            Some(payload),
            iat,
        )
    }

    fn params<'a>(
        &self,
        method: &'a str,
        path: &'a str,
        inner_content_type: &'a str,
        chunk: usize,
        exp: i64,
    ) -> adam_cose_stream::Params<'a> {
        adam_cose_stream::Params {
            alg: if self.is_ed25519() {
                adam_cose_stream::Alg::Ed25519
            } else {
                adam_cose_stream::Alg::Esp256
            },
            method,
            path,
            content_type: inner_content_type,
            exp,
            config: adam_cose_stream::StreamConfig::new(chunk),
        }
    }

    /// `data` as a signed single message: one `COSE_Sign1` that attaches it, with the configuration and the claims in its
    /// protected header. The configuration names [`MESSAGE_MAX`] as the longest body, so a longer `data` is written and refused
    /// by every verifier.
    #[must_use]
    pub fn message(
        &self,
        method: &str,
        path: &str,
        inner_content_type: &str,
        data: &[u8],
        exp: i64,
    ) -> SignedBody {
        let e = adam_cose_stream::encode_message(
            &|m| self.sign(m),
            self.kid,
            rand::<16>(&self.rng),
            &self.params(method, path, inner_content_type, MESSAGE_MAX, exp),
            data,
        );
        SignedBody {
            header: None,
            content_type: e.media_type,
            body: e.body,
        }
    }

    /// `data` as a signed stream in chunks of `chunk` bytes: item 0 (the configuration), item 1 (the header), then the chained
    /// chunks. The `Stream-Header` is items 0 and 1.
    ///
    /// # Panics
    /// When `chunk` is zero.
    #[must_use]
    pub fn stream(
        &self,
        method: &str,
        path: &str,
        inner_content_type: &str,
        data: &[u8],
        chunk: usize,
        exp: i64,
    ) -> SignedBody {
        let e = adam_cose_stream::encode_stream(
            &|m| self.sign(m),
            self.kid,
            rand::<16>(&self.rng),
            rand::<16>(&self.rng),
            &self.params(method, path, inner_content_type, chunk, exp),
            data,
        );
        SignedBody {
            header: Some(URL_SAFE_NO_PAD.encode(&e.header)),
            content_type: e.media_type,
            body: e.body,
        }
    }

    /// `data` the way a client signs a call with a body: a single message when it is at most [`MESSAGE_MAX`] bytes, a stream
    /// of [`STREAM_CHUNK`]-byte chunks above that.
    #[must_use]
    pub fn signed_body(
        &self,
        method: &str,
        path: &str,
        inner_content_type: &str,
        data: &[u8],
        exp: i64,
    ) -> SignedBody {
        if data.len() <= MESSAGE_MAX {
            self.message(method, path, inner_content_type, data, exp)
        } else {
            self.stream(method, path, inner_content_type, data, STREAM_CHUNK, exp)
        }
    }
}

/// The deterministic CBOR `[agent, content_sha256, msg, props_sha256, thread]` that `p` is the SHA-256 of (ADR-0034, "the
/// bytes of `p`"), as the `Prompt-Binding` header carries it (base64url).
///
/// # Panics
/// Never in practice.
#[must_use]
pub fn prompt_binding(
    agent: &str,
    content_sha256: &[u8],
    msg: &str,
    props_sha256: &[u8],
    thread: &str,
) -> Vec<u8> {
    encode(&Value::Array(vec![
        text(agent),
        bytes(content_sha256),
        text(msg),
        bytes(props_sha256),
        text(thread),
    ]))
    .expect("binding")
}

/// Seal a record the way the identity provider does: `[record, signature over "cert-cache/1" || kid || record]`.
///
/// # Panics
/// Never in practice.
#[must_use]
pub fn seal(idp: &Ed25519KeyPair, kid: &[u8], record: &KeyRecord) -> Vec<u8> {
    let body = encode(&Value::Array(vec![
        Value::Bool(record.key.ed25519),
        bytes(&record.key.public),
        text(&record.sub),
        text(&record.device),
        text(&record.kind),
        int(record.purpose),
        int(record.issuer_class),
        int(record.not_before),
        int(record.not_after),
    ]))
    .expect("record");
    let sig = idp.sign(&[b"cert-cache/1", kid, &body].concat());
    encode(&Value::Array(vec![bytes(&body), bytes(sig.as_ref())])).expect("sealed record")
}

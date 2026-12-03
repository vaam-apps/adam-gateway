//! The minimal COSE_Sign1 profile of ADR-0033 and ADR-0034 (as amended 2026-11-30): an untagged `COSE_Sign1` over
//! deterministic CBOR, a protected header of exactly `{4: kid, 15: {6: iat, 7: nonce}}`, no `alg` (the key's type gives
//! it), and an `external_aad` that starts `[1, use, alg]`. The reference verifier is
//! `crates/adam-service/tests/cose_signature_vectors.rs`; this is the same contract, written for a request path.

use ciborium::Value;

use crate::cbor::{as_int, bytes, encode, get, int, strict, text};
use crate::error::Reason;

/// The `kid`'s length: the first 8 bytes of the SHA-256 of the leaf's DER.
pub use adam_cose_stream::KID_LEN;
/// The nonce's length.
pub const NONCE_LEN: usize = 8;
/// A prompt envelope's use (ADR-0034 B3): the context is `[audience]`.
pub const USE_PROMPT: i64 = 2;
/// A request signature's use (ADR-0034 B3).
pub const USE_REQUEST: i64 = 4;
/// A WebSocket ticket's use (ADR-0068, amended 2026-12-02): the credential of the handshake.
pub const USE_WS_TICKET: i64 = 5;
/// A WebSocket message's use (ADR-0068, amended 2026-12-02): one client message, bound to its connection and its place.
pub const USE_WS_MESSAGE: i64 = 6;
/// The connection id's length: the first 16 bytes of a SHA-256.
pub const CONNECTION_ID_LEN: usize = 16;

pub use adam_cose_stream::{Key, sha256, to_be_signed};

/// A parsed `COSE_Sign1` of the profile.
#[derive(Debug)]
pub struct Msg {
    /// The protected header's bytes, as signed.
    pub prot: Vec<u8>,
    /// The key id.
    pub kid: Vec<u8>,
    /// Issued at, seconds.
    pub iat: i64,
    /// The nonce.
    pub nonce: Vec<u8>,
    /// The attached payload, if any.
    pub payload: Option<Vec<u8>>,
    /// The 64-byte signature.
    pub sig: Vec<u8>,
}

/// Structure only. The whole message and the protected header are deterministic CBOR; the unprotected header is empty;
/// the protected labels are exactly `{4, 15}` (an explicit `alg` is refused, even the right one); the claims exactly
/// `{6, 7}`; the `kid` and the nonce have their lengths; the payload is present or nil as `attached` says; the signature
/// is 64 bytes; no tag.
///
/// # Errors
/// [`Reason::Malformed`] for each of those.
pub fn parse(input: &[u8], attached: bool) -> Result<Msg, Reason> {
    let Some(Value::Array(a)) = strict(input) else {
        return Err(Reason::Malformed);
    };
    let [
        Value::Bytes(prot),
        Value::Map(un),
        payload,
        Value::Bytes(sig),
    ] = &a[..]
    else {
        return Err(Reason::Malformed);
    };
    if !un.is_empty() || sig.len() != 64 {
        return Err(Reason::Malformed);
    }
    let payload = match payload {
        Value::Bytes(p) => Some(p.clone()),
        Value::Null => None,
        _ => return Err(Reason::Malformed),
    };
    if payload.is_some() != attached {
        return Err(Reason::Malformed);
    }
    let h = strict(prot).ok_or(Reason::Malformed)?;
    let Value::Map(entries) = &h else {
        return Err(Reason::Malformed);
    };
    let mut labels: Vec<i64> = entries
        .iter()
        .map(|(k, _)| as_int(k).unwrap_or(-1))
        .collect();
    labels.sort_unstable();
    if labels != [4, 15] {
        return Err(Reason::Malformed);
    }
    let Some(Value::Bytes(kid)) = get(&h, 4) else {
        return Err(Reason::Malformed);
    };
    let claims = get(&h, 15).ok_or(Reason::Malformed)?;
    let Value::Map(cl) = claims else {
        return Err(Reason::Malformed);
    };
    let (Some(iat), Some(Value::Bytes(nonce))) = (get(claims, 6).and_then(as_int), get(claims, 7))
    else {
        return Err(Reason::Malformed);
    };
    if cl.len() != 2 || kid.len() != KID_LEN || nonce.len() != NONCE_LEN {
        return Err(Reason::Malformed);
    }
    Ok(Msg {
        prot: prot.clone(),
        kid: kid.clone(),
        iat,
        nonce: nonce.clone(),
        payload,
        sig: sig.clone(),
    })
}

/// The `external_aad`: `[1, use, alg, ...context]`.
#[must_use]
pub fn aad(purpose: i64, alg: i64, ctx: Vec<Value>) -> Vec<u8> {
    let mut v = vec![int(1), int(purpose), int(alg)];
    v.extend(ctx);
    encode(&Value::Array(v)).unwrap_or_default()
}

impl Msg {
    /// Verify the signature under `key`, for `purpose`, over the context a request carries.
    ///
    /// # Errors
    /// [`Reason::BadSignature`].
    pub fn verify(&self, key: &Key, purpose: i64, ctx: Vec<Value>) -> Result<(), Reason> {
        let tbs = to_be_signed(
            &self.prot,
            &aad(purpose, key.alg(), ctx),
            self.payload.as_deref().unwrap_or(&[]),
        );
        key.verify_raw(&tbs, &self.sig).map_err(Reason::from)
    }
}

/// The context of a request signature (use 4): `[audience, method, path, query or null, SHA-256 of the body]`.
#[must_use]
pub fn request_context(
    audience: &str,
    method: &str,
    path: &str,
    query: Option<&str>,
    body_sha256: &[u8],
) -> Vec<Value> {
    vec![
        text(audience),
        text(method),
        text(path),
        query.map_or(Value::Null, text),
        bytes(body_sha256),
    ]
}

/// The context of a WebSocket ticket (use 5): `[audience, path, origin or null]`. The origin is the `Origin` header as the
/// client sent it, `null` when it sent none (a native client). The ticket's attached payload is its `exp`, the deterministic
/// CBOR of one unsigned integer, so the signature covers it too.
#[must_use]
pub fn ticket_context(audience: &str, path: &str, origin: Option<&str>) -> Vec<Value> {
    vec![text(audience), text(path), origin.map_or(Value::Null, text)]
}

/// The context of a WebSocket message (use 6): `[connection id, sequence number]`. The first message of a connection is
/// number 0, and each verified message makes the next one expected.
#[must_use]
pub fn message_context(connection: &[u8], seq: u64) -> Vec<Value> {
    vec![bytes(connection), Value::Integer(seq.into())]
}

/// The id of the connection a ticket opens: the first 16 bytes of the SHA-256 of `"another.v1/connection"` and the
/// ticket's exact bytes. Both ends know it without a round trip. A ticket is claimed once, so no other connection has it.
#[must_use]
pub fn connection_id(ticket: &[u8]) -> [u8; CONNECTION_ID_LEN] {
    let digest = sha256(&[b"another.v1/connection".as_slice(), ticket].concat());
    let mut id = [0u8; CONNECTION_ID_LEN];
    id.copy_from_slice(&digest[..CONNECTION_ID_LEN]);
    id
}

/// The longest prompt binding the profile reads, in bytes.
pub const MAX_BINDING: usize = 1024;

/// What a prompt envelope's `p` stands for (ADR-0034, "the bytes of `p`"): the deterministic CBOR array
/// `[agent, content_sha256, msg, props_sha256, thread]`, which `p` is the SHA-256 of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding {
    /// The agent the message is for.
    pub agent: String,
    /// SHA-256 of the JCS form of the request's content.
    pub content_sha256: Vec<u8>,
    /// The message id.
    pub msg: String,
    /// SHA-256 of the JCS form of the request's forwarded props.
    pub props_sha256: Vec<u8>,
    /// The thread id.
    pub thread: String,
}

impl Binding {
    /// Read `raw` strictly: deterministic CBOR, an array of five, three text strings and two 32-byte hashes, nothing else.
    ///
    /// # Errors
    /// [`Reason::Malformed`] for each way it is not that.
    pub fn parse(raw: &[u8]) -> Result<Self, Reason> {
        if raw.len() > MAX_BINDING {
            return Err(Reason::Malformed);
        }
        let Some(Value::Array(a)) = strict(raw) else {
            return Err(Reason::Malformed);
        };
        let [
            Value::Text(agent),
            Value::Bytes(content_sha256),
            Value::Text(msg),
            Value::Bytes(props_sha256),
            Value::Text(thread),
        ] = &a[..]
        else {
            return Err(Reason::Malformed);
        };
        if content_sha256.len() != 32 || props_sha256.len() != 32 {
            return Err(Reason::Malformed);
        }
        Ok(Self {
            agent: agent.clone(),
            content_sha256: content_sha256.clone(),
            msg: msg.clone(),
            props_sha256: props_sha256.clone(),
            thread: thread.clone(),
        })
    }
}

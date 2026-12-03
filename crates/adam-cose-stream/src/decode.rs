//! The incremental verifier of the signed stream of ADR-0034 B10, `application/vnd.another.cose-stream+cbor-seq`: a header item (a `COSE_Sign1` whose
//! protected header is `{1: -19, 4: kid, -70000: -16}`), then chunks `[idx, final, data, sig]`.
//!
//! `mode=single` holds a body that fits one chunk: the header carries its length and SHA-256 and the one chunk carries no
//! signature, so the edge decides on the headers alone and only compares the digest when the body arrives.
//! `mode=sig` signs every chunk, chained to the one before. [`StreamBody`] returns only chunks that verified, and the proxy
//! aborts the upstream request on any error, so the service behind never sees an unverified byte.
//!
//! The reference verifier is `crates/adam-service/tests/cose_signature_vectors.rs`, `verify_stream`.

use std::collections::HashMap;

use ciborium::Value;

use crate::cbor::{Next, as_int, bytes, encode, get, next_item, strict, text};
use crate::error::Error;
use crate::key::{Key, sha256, to_be_signed};

/// The media type's base.
pub const MEDIA_TYPE: &str = "application/vnd.another.cose-stream+cbor-seq";
/// The longest `Stream-Header` the edge decodes (base64url characters).
pub const MAX_HEADER_B64: usize = 2048;
/// The algorithm a stream is signed with, named by the protected header's `alg` and the media type's `alg=` (ADR-0034 B10,
/// ADR-0072). The key's own type must agree: the message never chooses the algorithm a key verifies with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alg {
    /// Ed25519, COSE `-19`.
    Ed25519,
    /// ECDSA over P-256 with SHA-256, fully specified as ESP256, COSE `-9` (RFC 9864, *verified 2026-12-02*,
    /// <https://www.rfc-editor.org/rfc/rfc9864.txt>). The signature is the fixed 64-byte `r || s`.
    Esp256,
}

impl Alg {
    /// The COSE algorithm value.
    #[must_use]
    pub const fn cose(self) -> i64 {
        match self {
            Self::Ed25519 => -19,
            Self::Esp256 => -9,
        }
    }

    /// The algorithm a COSE value names, if a stream may use it.
    #[must_use]
    pub const fn from_cose(value: i64) -> Option<Self> {
        match value {
            -19 => Some(Self::Ed25519),
            -9 => Some(Self::Esp256),
            _ => None,
        }
    }
}

/// The key id's length: the first 8 bytes of the SHA-256 of the leaf's DER.
pub const KID_LEN: usize = 8;

/// How the stream is signed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// One signature over the whole body, which fits one chunk.
    Single,
    /// One signature per chunk.
    Sig,
}

/// The header item as it arrived, before its key is known.
#[derive(Debug)]
pub struct HeaderItem {
    /// The item's exact bytes.
    pub raw: Vec<u8>,
    /// The key id.
    pub kid: Vec<u8>,
    /// The algorithm the header names. [`HeaderItem::verify`] checks that the key's type agrees.
    pub alg: Alg,
    prot: Vec<u8>,
    payload: Vec<u8>,
    sig: Vec<u8>,
}

impl HeaderItem {
    /// Structure only.
    ///
    /// # Errors
    /// [`Error::Malformed`].
    pub fn parse(declared: &[u8]) -> Result<Self, Error> {
        let Some(Value::Array(a)) = strict(declared) else {
            return Err(Error::Malformed);
        };
        let [
            Value::Bytes(prot),
            Value::Map(un),
            Value::Bytes(payload),
            Value::Bytes(sig),
        ] = &a[..]
        else {
            return Err(Error::Malformed);
        };
        if !un.is_empty() || sig.len() != 64 {
            return Err(Error::Malformed);
        }
        let p = strict(prot).ok_or(Error::Malformed)?;
        let Value::Map(entries) = &p else {
            return Err(Error::Malformed);
        };
        let mut labels: Vec<i64> = entries
            .iter()
            .map(|(k, _)| as_int(k).unwrap_or(0))
            .collect();
        labels.sort_unstable();
        if labels != [-70000, 1, 4] || get(&p, -70000).and_then(as_int) != Some(-16) {
            return Err(Error::Malformed);
        }
        let alg = get(&p, 1)
            .and_then(as_int)
            .and_then(Alg::from_cose)
            .ok_or(Error::Malformed)?;
        let Some(Value::Bytes(kid)) = get(&p, 4) else {
            return Err(Error::Malformed);
        };
        if kid.len() != KID_LEN {
            return Err(Error::Malformed);
        }
        Ok(Self {
            raw: declared.to_vec(),
            kid: kid.clone(),
            alg,
            prot: prot.clone(),
            payload: payload.clone(),
            sig: sig.clone(),
        })
    }
}

/// What the request around the stream says, which the signed header must agree with.
pub struct Expect<'a> {
    /// The request's `Content-Type` (the media type and its parameters).
    pub media_type: &'a str,
    /// The request's method.
    pub method: &'a str,
    /// The request's path.
    pub path: &'a str,
    /// Now, seconds.
    pub now: i64,
    /// The latest `exp` the edge accepts, as seconds from now.
    pub max_lifetime: i64,
    /// The most bytes a stream may carry.
    pub max_total: u64,
}

/// A verified header: the claims the edge uses.
#[derive(Clone, Debug)]
pub struct StreamHeader {
    /// The mode.
    pub mode: Mode,
    /// Expiry, seconds. Also the replay claim's lifetime.
    pub exp: i64,
    /// The header's nonce, for the replay claim.
    pub nonce: Vec<u8>,
    /// The inner content type: what the signed bytes are (`-6`), which the upstream receives as `Content-Type`.
    pub content_type: String,
    /// The chunk size.
    pub chunk: u64,
    /// `events` or `bytes`.
    pub kind: String,
    sid: Vec<u8>,
    total: Option<u64>,
    digest: Option<Vec<u8>>,
    header_hash: Vec<u8>,
}

fn params(media: &str) -> Option<HashMap<&str, &str>> {
    let mut parts = media.split(';');
    if !parts.next()?.trim().eq_ignore_ascii_case(MEDIA_TYPE) {
        return None;
    }
    Some(
        parts
            .filter_map(|s| s.trim().split_once('='))
            .collect::<HashMap<_, _>>(),
    )
}

fn claim_text(m: &Value, k: i64) -> Option<&str> {
    match get(m, k) {
        Some(Value::Text(t)) => Some(t),
        _ => None,
    }
}

impl HeaderItem {
    /// Check the signature under `key` and the claims against the request.
    ///
    /// # Errors
    /// [`Error::BadSignature`], [`Error::Malformed`], [`Error::Expired`] or [`Error::TooLarge`].
    pub fn verify(&self, key: &Key, expect: &Expect<'_>) -> Result<StreamHeader, Error> {
        // the key's type decides the algorithm; a header that names the other one is malformed, never tried
        if key.alg() != self.alg.cose() {
            return Err(Error::Malformed);
        }
        let tbs = to_be_signed(&self.prot, &[], &self.payload);
        key.verify_raw(&tbs, &self.sig)?;
        let m = strict(&self.payload).ok_or(Error::Malformed)?;
        let p = params(expect.media_type).ok_or(Error::Malformed)?;
        let (mode, kind) = (
            claim_text(&m, -12).ok_or(Error::Malformed)?,
            claim_text(&m, -7).ok_or(Error::Malformed)?,
        );
        let chunk = get(&m, -4)
            .and_then(as_int)
            .and_then(|c| u64::try_from(c).ok())
            .filter(|c| *c > 0)
            .ok_or(Error::Malformed)?;
        if p.get("mode") != Some(&mode)
            || p.get("kind") != Some(&kind)
            || p.get("chunk").and_then(|c| c.parse::<u64>().ok()) != Some(chunk)
            || p.get("alg").and_then(|a| a.parse::<i64>().ok()) != Some(self.alg.cose())
            || p.get("v") != Some(&"1")
        {
            return Err(Error::Malformed);
        }
        // the claim that repeats the algorithm must agree with the protected header
        if get(&m, -3)
            .and_then(as_int)
            .is_some_and(|a| a != self.alg.cose())
        {
            return Err(Error::Malformed);
        }
        let mode = match mode {
            "single" => Mode::Single,
            "sig" => Mode::Sig,
            _ => return Err(Error::Malformed),
        };
        if claim_text(&m, -8) != Some(expect.method) || claim_text(&m, -9) != Some(expect.path) {
            return Err(Error::Malformed);
        }
        let exp = get(&m, 4).and_then(as_int).ok_or(Error::Malformed)?;
        if exp < expect.now || exp > expect.now.saturating_add(expect.max_lifetime) {
            return Err(Error::Expired);
        }
        let (Some(Value::Bytes(nonce)), Some(Value::Bytes(sid))) = (get(&m, 7), get(&m, -2)) else {
            return Err(Error::Malformed);
        };
        let total = get(&m, -11)
            .and_then(as_int)
            .and_then(|t| u64::try_from(t).ok());
        let digest = match get(&m, -13) {
            Some(Value::Bytes(d)) if d.len() == 32 => Some(d.clone()),
            Some(_) => return Err(Error::Malformed),
            None => None,
        };
        if mode == Mode::Single && (digest.is_none() || total.is_none_or(|t| t > chunk)) {
            return Err(Error::Malformed);
        }
        if total.unwrap_or(0) > expect.max_total || chunk > expect.max_total {
            return Err(Error::TooLarge);
        }
        Ok(StreamHeader {
            mode,
            exp,
            nonce: nonce.clone(),
            content_type: claim_text(&m, -6)
                .unwrap_or("application/octet-stream")
                .to_owned(),
            chunk,
            kind: kind.to_owned(),
            sid: sid.clone(),
            total,
            digest,
            header_hash: sha256(&self.raw),
        })
    }
}

/// A stream's body, verified as it arrives.
pub struct StreamBody {
    hdr: StreamHeader,
    key: Key,
    declared: Vec<u8>,
    buf: Vec<u8>,
    header_seen: bool,
    done: bool,
    idx: i64,
    total: u64,
    max_total: u64,
    prev: Vec<u8>,
}

impl StreamBody {
    /// Start. `declared` is the `Stream-Header`'s decoded bytes: the body's first item must be the same bytes.
    #[must_use]
    pub fn new(hdr: StreamHeader, key: Key, declared: Vec<u8>, max_total: u64) -> Self {
        let prev = hdr.header_hash.clone();
        Self {
            hdr,
            key,
            declared,
            buf: Vec::new(),
            header_seen: false,
            done: false,
            idx: 0,
            total: 0,
            max_total,
            prev,
        }
    }

    /// The header's claims.
    #[must_use]
    pub fn header(&self) -> &StreamHeader {
        &self.hdr
    }

    /// Feed bytes; get back the chunks that verified, in order.
    ///
    /// # Errors
    /// An [`Error`]. After an error the stream is dead.
    pub fn push(&mut self, data: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        // the longest item the stream may hold: a chunk, its signature and the framing
        let limit = usize::try_from(self.hdr.chunk)
            .unwrap_or(usize::MAX)
            .saturating_add(512);
        let cap = limit.max(self.declared.len() + 16);
        loop {
            if self.done {
                return if self.buf.is_empty() {
                    Ok(out)
                } else {
                    Err(Error::Malformed)
                };
            }
            // The verdict on an item may depend only on its first `cap + 1` bytes, never on how much more has arrived:
            // a body cut into small reads and the same body read whole must be refused the same way.
            let window = &self.buf[..self.buf.len().min(cap.saturating_add(1))];
            let (item, used) = match next_item(window) {
                Next::Item(v, used) if used <= cap => (v, used),
                // an item that is complete only past the cap, or has no end within it, is too long whatever its shape
                Next::Item(..) => return Err(Error::Oversize),
                Next::Short if window.len() > cap => return Err(Error::Oversize),
                Next::Short => return Ok(out),
                Next::Malformed => return Err(Error::Malformed),
            };
            if self.header_seen {
                if let Some(chunk) = self.chunk(&item)? {
                    out.push(chunk);
                }
            } else {
                // the header travels twice and the two are the same bytes
                if self.buf[..used] != self.declared[..] {
                    return Err(Error::Mismatch);
                }
                self.header_seen = true;
            }
            self.buf.drain(..used);
        }
    }

    /// The input ended.
    ///
    /// # Errors
    /// [`Error::Truncated`] when the final chunk never came.
    pub fn finish(&self) -> Result<(), Error> {
        if self.done {
            Ok(())
        } else {
            Err(Error::Truncated)
        }
    }

    fn chunk(&mut self, item: &Value) -> Result<Option<Vec<u8>>, Error> {
        let Value::Array(c) = item else {
            return Err(Error::Malformed);
        };
        let [
            Value::Integer(i),
            Value::Bool(fin),
            Value::Bytes(data),
            Value::Bytes(csig),
        ] = &c[..]
        else {
            return Err(Error::Malformed);
        };
        if as_int(&Value::Integer(*i)) != Some(self.idx) {
            return Err(Error::OutOfOrder);
        }
        let len = data.len() as u64;
        if len > self.hdr.chunk || (self.hdr.kind == "bytes" && !*fin && len != self.hdr.chunk) {
            return Err(Error::Malformed);
        }
        self.total += len;
        if self.total > self.max_total {
            return Err(Error::TooLarge);
        }
        match self.hdr.mode {
            Mode::Single => {
                let digest = self.hdr.digest.as_deref().ok_or(Error::Malformed)?;
                if !*fin || !csig.is_empty() || Some(self.total) != self.hdr.total {
                    return Err(Error::Malformed);
                }
                if sha256(data) != digest {
                    return Err(Error::BadSignature);
                }
            }
            Mode::Sig => {
                let mut pl = self.hdr.sid.clone();
                pl.extend((self.idx as u64).to_be_bytes());
                pl.push(u8::from(*fin));
                pl.extend(&self.prev);
                pl.extend(sha256(data));
                if *fin {
                    pl.extend(self.total.to_be_bytes());
                }
                let tbs = encode(&Value::Array(vec![
                    text("AnotherStreamChunk/1"),
                    bytes(&self.hdr.header_hash),
                    bytes(&[]),
                    bytes(&pl),
                ]))
                .ok_or(Error::Malformed)?;
                self.key.verify_raw(&tbs, csig)?;
                self.prev = sha256(csig);
            }
        }
        self.idx += 1;
        if *fin {
            self.done = true;
        }
        Ok(Some(data.clone()))
    }
}

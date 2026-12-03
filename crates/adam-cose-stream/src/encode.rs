//! The encoder: the bytes a client sends. The caller signs; this crate never holds a private key.

use std::convert::Infallible;
use std::future::Future;
use std::task::{Context, Poll, Waker};

use ciborium::Value;

use crate::cbor::{bytes, encode as cbor, int, text};
use crate::decode::{Alg, KID_LEN, MEDIA_TYPE};
use crate::key::{sha256, to_be_signed};

/// What a stream says about itself.
pub struct Params<'a> {
    /// The key's algorithm: Ed25519 or ESP256 (P-256). It goes into the protected header, the claims and the media type.
    pub alg: Alg,
    /// The request's method.
    pub method: &'a str,
    /// The request's path.
    pub path: &'a str,
    /// The type of the signed bytes, which the service behind receives.
    pub content_type: &'a str,
    /// Expiry, seconds.
    pub exp: i64,
    /// `None`: `mode=single`. `Some(n)`: `mode=sig`, in chunks of `n` bytes.
    pub chunk: Option<usize>,
}

/// A signed stream, ready to send.
pub struct Encoded {
    /// The header item's bytes (`Stream-Header` is their base64url).
    pub header: Vec<u8>,
    /// The `Content-Type`.
    pub media_type: String,
    /// The body: the header item, then the chunks.
    pub body: Vec<u8>,
}

/// Encode `data` as a stream, with a signer that may wait (a platform keystore, a biometric prompt). `sign` is given the
/// bytes to sign and returns the 64-byte signature of the key `kid` names: Ed25519's `R || S` or P-256's fixed `r || s`. It is called once for `mode=single` and once per chunk, in order, for `mode=sig`. This crate has no runtime:
/// the future is the caller's to drive.
///
/// # Errors
/// The first error `sign` returns.
///
/// # Panics
/// Never in practice: every value is the profile's.
pub async fn encode_stream_with<S, Fut, E>(
    mut sign: S,
    kid: [u8; KID_LEN],
    nonce: [u8; 16],
    sid: [u8; 16],
    p: &Params<'_>,
    data: &[u8],
) -> Result<Encoded, E>
where
    S: FnMut(Vec<u8>) -> Fut,
    Fut: Future<Output = Result<Vec<u8>, E>>,
{
    let chunk_size = p.chunk.unwrap_or(1 << 20);
    let (mode, kind) = (if p.chunk.is_some() { "sig" } else { "single" }, "bytes");
    let prot = cbor(&Value::Map(vec![
        (int(1), int(p.alg.cose())),
        (int(4), bytes(&kid)),
        (int(-70000), int(-16)),
    ]))
    .expect("protected header");
    let mut claims = vec![
        (int(4), int(p.exp)),
        (int(7), bytes(&nonce)),
        (int(-1), int(1)),
        (int(-2), bytes(&sid)),
        (int(-3), int(p.alg.cose())),
        (int(-4), int(i64::try_from(chunk_size).unwrap_or(i64::MAX))),
        (int(-5), int(-16)),
        (int(-6), text(p.content_type)),
        (int(-7), text(kind)),
        (int(-8), text(p.method)),
        (int(-9), text(p.path)),
        (int(-10), text("req")),
        (int(-12), text(mode)),
    ];
    if p.chunk.is_none() {
        claims.push((int(-11), int(i64::try_from(data.len()).unwrap_or(i64::MAX))));
        claims.push((int(-13), bytes(&sha256(data))));
    }
    let payload = cbor(&Value::Map(claims)).expect("claims");
    let sig = sign(to_be_signed(&prot, &[], &payload)).await?;
    let header = cbor(&Value::Array(vec![
        bytes(&prot),
        Value::Map(Vec::new()),
        bytes(&payload),
        bytes(&sig),
    ]))
    .expect("header item");
    let mut body = header.clone();
    if p.chunk.is_none() {
        body.extend(
            cbor(&Value::Array(vec![
                int(0),
                Value::Bool(true),
                bytes(data),
                bytes(&[]),
            ]))
            .expect("chunk"),
        );
    } else {
        let hh = sha256(&header);
        let mut prev = hh.clone();
        let pieces: Vec<&[u8]> = if data.is_empty() {
            vec![&[][..]]
        } else {
            data.chunks(chunk_size).collect()
        };
        let last = pieces.len() - 1;
        let mut sent = 0u64;
        for (i, piece) in pieces.iter().enumerate() {
            let fin = i == last;
            sent += piece.len() as u64;
            let mut pl = sid.to_vec();
            pl.extend((i as u64).to_be_bytes());
            pl.push(u8::from(fin));
            pl.extend(&prev);
            pl.extend(sha256(piece));
            if fin {
                pl.extend(sent.to_be_bytes());
            }
            let tbs = cbor(&Value::Array(vec![
                text("AnotherStreamChunk/1"),
                bytes(&hh),
                bytes(&[]),
                bytes(&pl),
            ]))
            .expect("chunk to be signed");
            let csig = sign(tbs).await?;
            prev = sha256(&csig);
            body.extend(
                cbor(&Value::Array(vec![
                    int(i64::try_from(i).unwrap_or(0)),
                    Value::Bool(fin),
                    bytes(piece),
                    bytes(&csig),
                ]))
                .expect("chunk"),
            );
        }
    }
    Ok(Encoded {
        header,
        media_type: format!(
            "{MEDIA_TYPE}; v=1; chunk={chunk_size}; alg={}; kind={kind}; mode={mode}",
            p.alg.cose()
        ),
        body,
    })
}

/// Encode `data` as a stream with a signer that answers at once. The same bytes as [`encode_stream_with`]: this is it,
/// driven to its end.
///
/// # Panics
/// Never in practice: every value is the profile's.
pub fn encode_stream(
    sign: &dyn Fn(&[u8]) -> Vec<u8>,
    kid: [u8; KID_LEN],
    nonce: [u8; 16],
    sid: [u8; 16],
    p: &Params<'_>,
    data: &[u8],
) -> Encoded {
    let future = encode_stream_with(
        |m: Vec<u8>| std::future::ready(Ok::<_, Infallible>(sign(&m))),
        kid,
        nonce,
        sid,
        p,
        data,
    );
    let mut future = std::pin::pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    match future.as_mut().poll(&mut cx) {
        Poll::Ready(Ok(encoded)) => encoded,
        // a signer that answers at once never pends, and `Infallible` never errs
        Poll::Ready(Err(never)) => match never {},
        Poll::Pending => unreachable!("every signature is ready"),
    }
}

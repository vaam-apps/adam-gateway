//! The reference verifier of the COSE signature vectors (ADR-0033 and ADR-0034, amended 2026-11-30). It reads
//! `docs/adr/vectors/cose-signatures/` and gives every case the answer the vectors expect: every honest call
//! passes, every negative is refused with its reason. It is written against the ADRs, not against the generator
//! (`generate.py` is Python; this is Rust): two implementations that agree on 78 calls, 14 streams, 7 assertions
//! and the sealed records.
//!
//! The wire is the minimal profile: an untagged COSE_Sign1 over deterministic CBOR (RFC 8949 4.2.1), protected
//! header `{4 kid, 15 {6 iat, 7 nonce}}`, no `alg`, an empty unprotected header, the context rebuilt into
//! `external_aad` `[1, use, alg, ...]` by the verifier. The `kid` is the first 8 bytes of the SHA-256 of the leaf.
//! The purpose of a certificate is in its one URI SAN, `urn:another:use:<purpose>:...`.

use std::{cell::Cell, collections::HashMap, fs, path::PathBuf};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ciborium::Value;
use ring::digest::{SHA256, digest};
use ring::signature::{ECDSA_P256_SHA256_FIXED, ED25519, UnparsedPublicKey};
use rustls_pki_types::{CertificateDer, UnixTime};
use serde_json::Value as J;
use webpki::{
    BorrowedCertRevocationList, CertRevocationList, EndEntityCert, ExpirationPolicy,
    ExtendedKeyUsageValidator, KeyPurposeId, KeyPurposeIdIter, KeyUsage,
    RequiredEkuNotFoundContext, RevocationCheckDepth, RevocationOptionsBuilder,
    UnknownStatusPolicy,
};

type Reason = &'static str;

const GATEWAY_AUD: &str = "https://models.test.invalid";
const API_AUD: &str = "https://api.test.invalid";
const ORCH: &str = "spiffe://another/ns/another-agentic/sa/orchestrator";
const SIGNING_CLIENTS: [&str; 4] = [
    "another-direct",
    "another-direct-software",
    "another-store",
    "another-web",
];
const EKU_CODE_SIGNING: &str = "1.3.6.1.5.5.7.3.3";
const KID_LEN: usize = 8;
const NONCE_LEN: usize = 8;

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/adr/vectors/cose-signatures")
}
fn load(name: &str) -> J {
    serde_json::from_str(&fs::read_to_string(dir().join(name)).unwrap()).unwrap()
}
fn unb64(s: &str) -> Vec<u8> {
    URL_SAFE_NO_PAD.decode(s).unwrap()
}
fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}
fn sha(b: &[u8]) -> Vec<u8> {
    digest(&SHA256, b).as_ref().to_vec()
}
fn time(secs: i64) -> UnixTime {
    UnixTime::since_unix_epoch(std::time::Duration::from_secs(
        u64::try_from(secs).unwrap_or(0),
    ))
}

// ---- deterministic CBOR ------------------------------------------------------------------------

fn head(major: u8, n: u64, out: &mut Vec<u8>) {
    let m = major << 5;
    match n {
        0..=23 => out.push(m | n as u8),
        24..=0xff => out.extend([m | 24, n as u8]),
        0x100..=0xffff => {
            out.push(m | 25);
            out.extend((n as u16).to_be_bytes());
        }
        0x1_0000..=0xffff_ffff => {
            out.push(m | 26);
            out.extend((n as u32).to_be_bytes());
        }
        _ => {
            out.push(m | 27);
            out.extend(n.to_be_bytes());
        }
    }
}
fn enc(v: &Value) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    fn go(v: &Value, out: &mut Vec<u8>) -> Option<()> {
        match v {
            Value::Integer(i) => {
                let i = i128::from(*i);
                if i >= 0 {
                    head(0, u64::try_from(i).ok()?, out)
                } else {
                    head(1, u64::try_from(-1 - i).ok()?, out)
                }
            }
            Value::Bytes(b) => {
                head(2, b.len() as u64, out);
                out.extend(b);
            }
            Value::Text(t) => {
                head(3, t.len() as u64, out);
                out.extend(t.as_bytes());
            }
            Value::Array(a) => {
                head(4, a.len() as u64, out);
                for x in a {
                    go(x, out)?;
                }
            }
            Value::Map(m) => {
                let mut e: Vec<(Vec<u8>, Vec<u8>)> = vec![];
                for (k, x) in m {
                    let (mut kb, mut xb) = (vec![], vec![]);
                    go(k, &mut kb)?;
                    go(x, &mut xb)?;
                    e.push((kb, xb));
                }
                e.sort();
                if e.windows(2).any(|w| w[0].0 == w[1].0) {
                    return None;
                }
                head(5, e.len() as u64, out);
                for (k, x) in e {
                    out.extend(k);
                    out.extend(x);
                }
            }
            Value::Bool(b) => out.push(if *b { 0xf5 } else { 0xf4 }),
            Value::Null => out.push(0xf6),
            _ => return None,
        }
        Some(())
    }
    go(v, &mut out)?;
    Some(out)
}
/// Exactly one item, and only if it is its own deterministic encoding.
fn strict(bytes: &[u8]) -> Option<Value> {
    let mut cur = bytes;
    let v: Value = ciborium::de::from_reader(&mut cur).ok()?;
    if !cur.is_empty() || enc(&v)? != bytes {
        return None;
    }
    Some(v)
}
fn int(i: i64) -> Value {
    Value::Integer(i.into())
}
fn text(s: &str) -> Value {
    Value::Text(s.into())
}
fn bs(b: &[u8]) -> Value {
    Value::Bytes(b.to_vec())
}
fn get(v: &Value, k: i64) -> Option<&Value> {
    let Value::Map(m) = v else { return None };
    m.iter()
        .find(|(a, _)| matches!(a, Value::Integer(i) if i128::from(*i) == i128::from(k)))
        .map(|(_, b)| b)
}
fn as_int(v: &Value) -> Option<i64> {
    match v {
        Value::Integer(i) => i64::try_from(i128::from(*i)).ok(),
        _ => None,
    }
}

// ---- certificates ------------------------------------------------------------------------------

fn pem_der(pem: &str) -> Vec<u8> {
    let body: String = pem
        .lines()
        .skip_while(|l| !l.starts_with("-----BEGIN"))
        .skip(1)
        .take_while(|l| !l.starts_with("-----END"))
        .collect();
    base64::engine::general_purpose::STANDARD
        .decode(body)
        .unwrap()
}
fn oid_content(dotted: &str) -> Vec<u8> {
    let arcs: Vec<u128> = dotted.split('.').map(|a| a.parse().unwrap()).collect();
    let mut out = vec![u8::try_from(arcs[0] * 40 + arcs[1]).unwrap()];
    for &arc in &arcs[2..] {
        let mut chunk = vec![u8::try_from(arc & 0x7f).unwrap()];
        let mut rest = arc >> 7;
        while rest > 0 {
            chunk.push(u8::try_from(rest & 0x7f).unwrap() | 0x80);
            rest >>= 7;
        }
        chunk.reverse();
        out.extend(chunk);
    }
    out
}
/// The leaf names exactly `codeSigning`; a CA names none. webpki asks the validator of each certificate of the path.
struct OneUseLeaf {
    required: &'static [u8],
    leaf_checked: Cell<bool>,
}
impl ExtendedKeyUsageValidator for OneUseLeaf {
    fn validate(&self, iter: KeyPurposeIdIter<'_, '_>) -> Result<(), webpki::Error> {
        let is_leaf = !self.leaf_checked.replace(true);
        let (mut present, mut ours) = (Vec::new(), false);
        for id in iter {
            let id = id?;
            ours |= id == KeyPurposeId::new(self.required);
            present.push(id.to_decoded_oid());
        }
        if is_leaf && ours && present.len() == 1 || (!is_leaf && present.is_empty()) {
            return Ok(());
        }
        Err(webpki::Error::RequiredEkuNotFoundContext(
            RequiredEkuNotFoundContext {
                required: KeyUsage::required(self.required),
                present,
            },
        ))
    }
}
fn der_tlv(buf: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = buf.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (len, rest) = if first < 0x80 {
        (usize::from(first), rest)
    } else {
        let (lb, rest) = rest.split_at_checked(usize::from(first & 0x7f))?;
        (
            lb.iter().fold(0usize, |a, b| (a << 8) | usize::from(*b)),
            rest,
        )
    };
    let (c, rest) = rest.split_at_checked(len)?;
    Some((tag, c, rest))
}
#[derive(Clone)]
struct Key {
    ed25519: bool,
    public: Vec<u8>,
}
fn leaf_key(der: &[u8]) -> Option<Key> {
    let (_, cert, _) = der_tlv(der)?;
    let (_, tbs, _) = der_tlv(cert)?;
    let mut f = tbs;
    let (tag, _, rest) = der_tlv(f)?;
    if tag == 0xa0 {
        f = rest;
    }
    let mut rest = der_tlv(f)?.2;
    for _ in 0..4 {
        rest = der_tlv(rest)?.2;
    }
    let (_, spki, _) = der_tlv(rest)?;
    let (_, alg, rest) = der_tlv(spki)?;
    let (_, oid, _) = der_tlv(alg)?;
    let (_, bits, _) = der_tlv(rest)?;
    let ed25519 = oid == [0x2b, 0x65, 0x70];
    if !ed25519 && oid != [0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01] {
        return None;
    }
    Some(Key {
        ed25519,
        public: bits.get(1..)?.to_vec(),
    })
}
fn raw_verify(key: &Key, msg: &[u8], sig: &[u8]) -> Result<(), Reason> {
    let alg: &dyn ring::signature::VerificationAlgorithm = if key.ed25519 {
        &ED25519
    } else {
        &ECDSA_P256_SHA256_FIXED
    };
    UnparsedPublicKey::new(alg, &key.public)
        .verify(msg, sig)
        .map_err(|_| "bad_signature")
}
fn alg_of(key: &Key) -> i64 {
    if key.ed25519 { -19 } else { -9 }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Purpose {
    Prompt,
    Turn,
    Request,
    Statement,
    Git,
}
#[derive(PartialEq, Eq, Debug)]
enum Holder {
    Person {
        sub: String,
        kind: String,
        device: String,
    },
    Workload(String),
    Agent(String),
}
/// `urn:another:use:<purpose>:person:<sub>:<kind>:<device>`, and the workload and agent forms.
fn parse_use_san(uri: &str) -> Option<(Purpose, Holder)> {
    let rest = uri.strip_prefix("urn:another:use:")?;
    let (purpose, rest) = rest.split_once(':')?;
    let purpose = match purpose {
        "prompt" => Purpose::Prompt,
        "turn" => Purpose::Turn,
        "request" => Purpose::Request,
        "statement" => Purpose::Statement,
        "git" => Purpose::Git,
        _ => return None,
    };
    let (kind, id) = rest.split_once(':')?;
    let holder = match kind {
        "person" => {
            let [sub, kind, device] = id.split(':').collect::<Vec<_>>()[..] else {
                return None;
            };
            // `agent` is a cloud run's leaf (ADR-0040) and only signs turns
            if sub.is_empty()
                || device.is_empty()
                || !["phone", "desktop", "web", "agent"].contains(&kind)
                || (kind == "agent" && purpose != Purpose::Turn)
            {
                return None;
            }
            Holder::Person {
                sub: sub.into(),
                kind: kind.into(),
                device: device.into(),
            }
        }
        "workload" if !id.is_empty() => Holder::Workload(id.into()),
        "agent" if !id.is_empty() => Holder::Agent(id.into()),
        _ => return None,
    };
    Some((purpose, holder))
}

struct Trust {
    root: CertificateDer<'static>,
    workload: CertificateDer<'static>,
    devices: CertificateDer<'static>,
    workload_crl: Vec<u8>,
    devices_crl: Vec<u8>,
}
fn trust() -> Trust {
    let rd = |n: &str| pem_der(&fs::read_to_string(dir().join("chain").join(n)).unwrap());
    Trust {
        root: rd("root.test-only.crt.pem").into(),
        workload: rd("workload-intermediate.test-only.crt.pem").into(),
        devices: rd("devices-intermediate.test-only.crt.pem").into(),
        workload_crl: rd("workload-intermediate.test-only.crl.pem"),
        devices_crl: rd("devices-intermediate.test-only.crl.pem"),
    }
}

#[derive(Clone, Copy)]
enum Signer<'a> {
    Orchestrator,
    /// a cloud run's turn leaf: the run's person and the run's id in the SAN
    CloudRun(&'a str, &'a str),
    Person(&'a str, Purpose),
}
struct Ctx {
    now: i64,
    crl_fetched_at: i64,
    run_id: String,
    run_person: String,
    azp: String,
    seen: Vec<J>,
}
type Registry = HashMap<Vec<u8>, Vec<Vec<u8>>>;

/// The key step: the `kid` is registered, the registered chain is valid at the call's time and at the
/// signature's `iat` through the pinned intermediate with `codeSigning`, its one URI SAN names the signer's
/// purpose and holder, the CRL is fresh and does not list it. Returns the leaf's key.
fn resolve(
    t: &Trust,
    reg: &Registry,
    ctx: &Ctx,
    kid: &[u8],
    signer: Signer<'_>,
    iat: i64,
) -> Result<Key, Reason> {
    let chain = reg.get(kid).ok_or("unknown_key")?;
    let [leaf_der, intermediate, ..] = &chain[..] else {
        return Err("bad_chain");
    };
    if sha(leaf_der)[..KID_LEN] != *kid {
        return Err("bad_chain");
    }
    let key = leaf_key(leaf_der).ok_or("bad_chain")?;
    let (want, pinned, crl_der) = match signer {
        Signer::Orchestrator => (Purpose::Statement, &t.workload, &t.workload_crl),
        Signer::CloudRun(..) => (Purpose::Turn, &t.workload, &t.workload_crl),
        Signer::Person(_, p) => (p, &t.devices, &t.devices_crl),
    };
    let leaf_cert = CertificateDer::from(leaf_der.clone());
    let leaf = EndEntityCert::try_from(&leaf_cert).map_err(|_| "bad_chain")?;
    let inter: CertificateDer<'static> = intermediate.clone().into();
    let anchors = [webpki::anchor_from_trusted_cert(&t.root).expect("root")];
    let algs = [webpki::ring::ED25519];
    let validator = || OneUseLeaf {
        required: Box::leak(oid_content(EKU_CODE_SIGNING).into_boxed_slice()),
        leaf_checked: Cell::new(false),
    };
    let chain_error = |e: webpki::Error| match e {
        webpki::Error::CertExpired { .. } | webpki::Error::CertNotValidYet { .. } => "expired",
        webpki::Error::CertRevoked => "revoked",
        webpki::Error::CrlExpired { .. } | webpki::Error::UnknownRevocationStatus => "crl_stale",
        _ => "bad_chain",
    };
    for at in [ctx.now, iat] {
        leaf.verify_for_usage(
            &algs,
            &anchors,
            std::slice::from_ref(&inter),
            time(at),
            validator(),
            None,
            None,
        )
        .map_err(chain_error)?;
    }
    if inter.as_ref() != pinned.as_ref() {
        return Err("bad_chain");
    }
    let uris: Vec<&str> = leaf.valid_uri_names().collect();
    let [uri] = uris[..] else {
        return Err("bad_chain");
    };
    let (purpose, holder) = parse_use_san(uri).ok_or("bad_chain")?;
    if purpose != want {
        return Err("bad_chain");
    }
    match (signer, &holder) {
        (Signer::Orchestrator, Holder::Workload(id)) if id == ORCH => {}
        (Signer::CloudRun(owner, run), Holder::Person { sub, kind, device }) if kind == "agent" => {
            if sub != owner {
                return Err("not_owner");
            }
            if device != run {
                return Err("bad_chain");
            }
        }
        (Signer::Person(owner, _), Holder::Person { sub, kind, .. }) if kind != "agent" => {
            if kind == "web" && key.ed25519 {
                return Err("bad_chain");
            }
            if sub != owner {
                return Err("not_owner");
            }
        }
        _ => return Err("bad_chain"),
    }
    if ctx.now - ctx.crl_fetched_at > 7200 {
        return Err("crl_stale");
    }
    let crl: CertRevocationList<'_> = BorrowedCertRevocationList::from_der(crl_der)
        .map_err(|_| "crl_stale")?
        .into();
    let crls = [&crl];
    let revocation = RevocationOptionsBuilder::new(&crls)
        .expect("one CRL")
        .with_depth(RevocationCheckDepth::EndEntity)
        .with_status_policy(UnknownStatusPolicy::Deny)
        .with_expiration_policy(ExpirationPolicy::Enforce)
        .build();
    leaf.verify_for_usage(
        &algs,
        &anchors,
        std::slice::from_ref(&inter),
        time(ctx.now),
        validator(),
        Some(revocation),
        None,
    )
    .map_err(chain_error)?;
    Ok(key)
}

// ---- the minimal profile -----------------------------------------------------------------------

struct Msg {
    prot: Vec<u8>,
    kid: Vec<u8>,
    iat: i64,
    nonce: Vec<u8>,
    payload: Option<Vec<u8>>,
    sig: Vec<u8>,
}
/// Structure only: the whole message and the protected header are deterministic CBOR; the unprotected header is
/// empty; the protected labels are exactly {4, 15} (an explicit `alg` is refused, even the right one); the claims
/// exactly {6, 7}; the `kid` and the nonce have their lengths; the payload is present or nil as `attached` says;
/// the signature is 64 bytes; no tag.
fn parse(bytes: &[u8], attached: bool) -> Result<Msg, Reason> {
    let Some(Value::Array(a)) = strict(bytes) else {
        return Err("malformed");
    };
    let [
        Value::Bytes(prot),
        Value::Map(un),
        payload,
        Value::Bytes(sig),
    ] = &a[..]
    else {
        return Err("malformed");
    };
    if !un.is_empty() || sig.len() != 64 {
        return Err("malformed");
    }
    let payload = match payload {
        Value::Bytes(p) => Some(p.clone()),
        Value::Null => None,
        _ => return Err("malformed"),
    };
    if payload.is_some() != attached {
        return Err("malformed");
    }
    let h = strict(prot).ok_or("malformed")?;
    let Value::Map(entries) = &h else {
        return Err("malformed");
    };
    let mut labels: Vec<i64> = entries
        .iter()
        .map(|(k, _)| as_int(k).unwrap_or(-1))
        .collect();
    labels.sort_unstable();
    if labels != [4, 15] {
        return Err("malformed");
    }
    let Some(Value::Bytes(kid)) = get(&h, 4) else {
        return Err("malformed");
    };
    let claims = get(&h, 15).ok_or("malformed")?;
    let Value::Map(cl) = claims else {
        return Err("malformed");
    };
    let (Some(iat), Some(Value::Bytes(nonce))) = (get(claims, 6).and_then(as_int), get(claims, 7))
    else {
        return Err("malformed");
    };
    if cl.len() != 2 || kid.len() != KID_LEN || nonce.len() != NONCE_LEN {
        return Err("malformed");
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
fn aad(purpose: i64, alg: i64, ctx: Vec<Value>) -> Vec<u8> {
    let mut v = vec![int(1), int(purpose), int(alg)];
    v.extend(ctx);
    enc(&Value::Array(v)).unwrap()
}
impl Msg {
    /// The verifier's AAD holds the algorithm of the KEY, never one the message names.
    fn verify(&self, key: &Key, purpose: i64, ctx: Vec<Value>) -> Result<(), Reason> {
        let tbs = enc(&Value::Array(vec![
            text("Signature1"),
            bs(&self.prot),
            bs(&aad(purpose, alg_of(key), ctx)),
            bs(self.payload.as_deref().unwrap_or(&[])),
        ]))
        .unwrap();
        raw_verify(key, &tbs, &self.sig)
    }
}
fn q(query: &J) -> Value {
    query.as_str().map_or(Value::Null, text)
}

struct Call<'a> {
    headers: &'a J,
    request: &'a J,
}
impl Call<'_> {
    fn header(&self, n: &str) -> Option<Vec<u8>> {
        self.headers.get(n).and_then(J::as_str).map(unb64)
    }
    fn body(&self) -> &[u8] {
        self.request["body"].as_str().unwrap().as_bytes()
    }
    fn s(&self, k: &str) -> &str {
        self.request[k].as_str().unwrap()
    }
}

fn envelope(
    t: &Trust,
    reg: &Registry,
    ctx: &Ctx,
    env: &[u8],
    aud: &str,
    owner: &str,
    window: (i64, i64),
) -> Result<(Vec<u8>, Vec<u8>), Reason> {
    let m = parse(env, true)?;
    if m.payload.as_ref().map(Vec::len) != Some(32) {
        return Err("malformed");
    }
    let key = resolve(
        t,
        reg,
        ctx,
        &m.kid,
        Signer::Person(owner, Purpose::Prompt),
        m.iat,
    )?;
    m.verify(&key, 2, vec![text(aud)])?;
    if m.iat < window.0 || m.iat > window.1 {
        return Err("expired");
    }
    Ok((m.kid, m.nonce))
}

fn seen_has(ctx: &Ctx, kind: &str, id: &[u8], nonce: Option<&[u8]>, other_run: bool) -> bool {
    ctx.seen.iter().any(|s| {
        s["kind"] == kind
            && s["id"].as_str().map(unb64).as_deref() == Some(id)
            && nonce.is_none_or(|n| s["nonce"].as_str().map(unb64).as_deref() == Some(n))
            && (!other_run || s["run"].as_str() != Some(ctx.run_id.as_str()))
    })
}

fn verify_call(t: &Trust, reg: &Registry, ctx: &Ctx, call: &Call<'_>) -> Result<(), Reason> {
    let (st, env, tn) = (
        call.header("Prompt-Statement"),
        call.header("Prompt-User-Signature"),
        call.header("Turn-Signature"),
    );
    let query = &call.request["query"];
    // 0. the path: a statement is the cloud's, an envelope alone the device's, neither is missing
    let (binding, statement_jti, envelope_ids, cloud) = if let Some(st) = st {
        let m = parse(&st, true)?;
        let key = resolve(t, reg, ctx, &m.kid, Signer::Orchestrator, m.iat)?;
        m.verify(
            &key,
            1,
            vec![text(GATEWAY_AUD), text(&ctx.run_person), text(&ctx.azp)],
        )?;
        if m.iat > ctx.now + 60 || ctx.now > m.iat + 86400 {
            return Err("expired");
        }
        let Some(Value::Array(p)) = m.payload.as_deref().and_then(strict) else {
            return Err("malformed");
        };
        let [
            Value::Text(_),
            Value::Text(_),
            Value::Text(_),
            Value::Text(_),
            Value::Bytes(_),
            env_hash,
            Value::Text(_),
        ] = &p[..]
        else {
            return Err("malformed");
        };
        let mut ids = None;
        if SIGNING_CLIENTS.contains(&ctx.azp.as_str()) || env.is_some() {
            let env = env.as_deref().ok_or("missing")?;
            let Value::Bytes(h) = env_hash else {
                return Err("missing");
            };
            if sha(env) != *h {
                return Err("mismatch");
            }
            ids = Some(envelope(
                t,
                reg,
                ctx,
                env,
                API_AUD,
                &ctx.run_person,
                (m.iat - 300, m.iat + 60),
            )?);
        }
        (m.nonce.clone(), Some(m.nonce), ids, true)
    } else {
        let env = env.ok_or("missing")?;
        let ids = envelope(
            t,
            reg,
            ctx,
            &env,
            GATEWAY_AUD,
            &ctx.run_person,
            (ctx.now - 86400, ctx.now + 60),
        )?;
        (ids.1.clone(), None, Some(ids), false)
    };
    // 4. replay against other runs
    if let Some(j) = &statement_jti
        && seen_has(ctx, "statement_jti", j, None, true)
    {
        return Err("replayed");
    }
    if let Some((k, n)) = &envelope_ids
        && seen_has(ctx, "envelope", k, Some(n), true)
    {
        return Err("replayed");
    }
    // 5. the turn signature
    let tn = tn.ok_or("missing")?;
    let m = parse(&tn, false)?;
    let signer = if cloud {
        Signer::CloudRun(&ctx.run_person, &ctx.run_id)
    } else {
        Signer::Person(&ctx.run_person, Purpose::Turn)
    };
    let key = resolve(t, reg, ctx, &m.kid, signer, m.iat)?;
    let tc = vec![
        text(&ctx.run_id),
        text(call.s("method")),
        text(call.s("path")),
        q(query),
        bs(&sha(call.body())),
        bs(&binding),
    ];
    m.verify(&key, 3, tc)?;
    if m.iat < ctx.now - 300 || m.iat > ctx.now + 60 {
        return Err("expired");
    }
    if seen_has(ctx, "turn", &m.kid, Some(&m.nonce), false) {
        return Err("replayed");
    }
    Ok(())
}

fn verify_request(t: &Trust, reg: &Registry, ctx: &Ctx, call: &Call<'_>) -> Result<(), Reason> {
    let msg = call.header("Request-Signature").ok_or("missing")?;
    let m = parse(&msg, false)?;
    let key = resolve(
        t,
        reg,
        ctx,
        &m.kid,
        Signer::Person(&ctx.run_person, Purpose::Request),
        m.iat,
    )?;
    m.verify(
        &key,
        4,
        vec![
            text(API_AUD),
            text(call.s("method")),
            text(call.s("path")),
            q(&call.request["query"]),
            bs(&sha(call.body())),
        ],
    )?;
    if m.iat < ctx.now - 300 || m.iat > ctx.now + 60 {
        return Err("expired");
    }
    if seen_has(ctx, "request", &m.kid, Some(&m.nonce), false) {
        return Err("replayed");
    }
    Ok(())
}

fn registry(calls: &J) -> Registry {
    calls["key_registry"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                unhex(e["kid"].as_str().unwrap()),
                e["chain"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|c| unb64(c.as_str().unwrap()))
                    .collect(),
            )
        })
        .collect()
}
fn context(c: &J) -> Ctx {
    Ctx {
        now: c["now"].as_i64().unwrap(),
        crl_fetched_at: c["crl_fetched_at"].as_i64().unwrap(),
        run_id: c["run_id"].as_str().unwrap().into(),
        run_person: c["run_person"].as_str().unwrap().into(),
        azp: c["azp"].as_str().unwrap().into(),
        seen: c["seen"].as_array().unwrap().clone(),
    }
}

// ---- the tests ---------------------------------------------------------------------------------

#[test]
fn every_call_gets_its_expected_answer() {
    let calls = load("calls.json");
    let (t, base) = (trust(), registry(&calls));
    let mut allowed = 0;
    let mut wrong: Vec<String> = vec![];
    let mut reasons = std::collections::BTreeSet::new();
    for case in calls["cases"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let mut reg = base.clone();
        if let Some(p) = case["registry_patch"].as_object() {
            for (kid, chain) in p {
                reg.insert(
                    unb64(kid),
                    chain
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|c| unb64(c.as_str().unwrap()))
                        .collect(),
                );
            }
        }
        let ctx = context(&case["context"]);
        let call = Call {
            headers: &case["headers"],
            request: &case["request"],
        };
        let got = if call.header("Prompt-Statement").is_none()
            && call.header("Prompt-User-Signature").is_none()
            && call.header("Turn-Signature").is_none()
        {
            verify_request(&t, &reg, &ctx, &call)
        } else {
            verify_call(&t, &reg, &ctx, &call)
        };
        let want = &case["expect"];
        if want["result"] == "allow" {
            if got != Ok(()) {
                wrong.push(format!("{id}: expected allow, got {got:?}"));
            }
            allowed += 1;
        } else {
            let reason = want["reason"].as_str().unwrap();
            if got != Err(reason) {
                wrong.push(format!(
                    "{id}: expected {reason}, got {got:?} ({})",
                    case["description"]
                ));
            }
            reasons.insert(reason.to_owned());
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    println!("{allowed} honest calls pass; refusals use {reasons:?}");
    assert_eq!(allowed, 8);
    for r in [
        "bad_signature",
        "bad_chain",
        "malformed",
        "missing",
        "mismatch",
        "expired",
        "revoked",
        "crl_stale",
        "not_owner",
        "replayed",
        "unknown_key",
    ] {
        assert!(reasons.contains(r), "no case refuses with `{r}`");
    }
}
fn hex_of(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[test]
fn every_leaf_has_one_purpose_in_its_san_and_a_kid_that_is_its_hash() {
    let calls = load("calls.json");
    let kids = load("kids.json");
    let mut seen = std::collections::BTreeSet::new();
    for e in calls["key_registry"].as_array().unwrap() {
        let leaf = unb64(e["chain"][0].as_str().unwrap());
        let kid = unhex(e["kid"].as_str().unwrap());
        assert_eq!(sha(&leaf)[..KID_LEN], kid[..], "{}", e["stem"]);
        assert!(seen.insert(kid), "a kid is registered once");
        let cert = CertificateDer::from(leaf);
        let c = EndEntityCert::try_from(&cert).unwrap();
        let uris: Vec<&str> = c.valid_uri_names().collect();
        let stem = e["stem"].as_str().unwrap();
        match stem {
            "request-two-uses" => assert_eq!(uris.len(), 2, "two purposes"),
            "request-old-san" => assert!(
                parse_use_san(uris[0]).is_none(),
                "the old grammar has no purpose"
            ),
            _ => assert!(
                parse_use_san(uris[0]).is_some() && uris.len() == 1,
                "{stem}: {uris:?}"
            ),
        }
    }
    // a registry refuses a second, different leaf with a known kid: here a 2-byte kid collides
    let (a, b) = (
        unhex(kids["collision"]["first"].as_str().unwrap()),
        unhex(kids["collision"]["second"].as_str().unwrap()),
    );
    assert_ne!(a, b);
    assert_eq!(sha(&a)[..2], sha(&b)[..2]);
    assert_eq!(
        hex_of(&sha(&a)[..2]),
        kids["collision"]["kid"].as_str().unwrap()
    );
    // at 8 bytes the test PKI has no collision
    let all: std::collections::BTreeSet<&str> = kids["kids"]
        .as_object()
        .unwrap()
        .values()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(all.len(), kids["kids"].as_object().unwrap().len());
}

#[test]
fn the_role_assertions() {
    let a = load("assertions.json");
    let pubkey = Key {
        ed25519: true,
        public: unhex(a["idp_public_key"].as_str().unwrap()),
    };
    let kid = unhex(a["idp_kid"].as_str().unwrap());
    for case in a["cases"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let c = &case["context"];
        let got = (|| -> Result<(), Reason> {
            let Some(Value::Array(arr)) = strict(&unb64(case["message"].as_str().unwrap())) else {
                return Err("malformed");
            };
            let [
                Value::Bytes(prot),
                Value::Map(un),
                Value::Bytes(payload),
                Value::Bytes(sig),
            ] = &arr[..]
            else {
                return Err("malformed");
            };
            if !un.is_empty() {
                return Err("malformed");
            }
            let h = strict(prot).ok_or("malformed")?;
            let Some(Value::Bytes(k)) = get(&h, 4) else {
                return Err("malformed");
            };
            if *k != kid {
                return Err("unknown_key");
            }
            let tbs = enc(&Value::Array(vec![
                text("Signature1"),
                bs(prot),
                bs(&[]),
                bs(payload),
            ]))
            .unwrap();
            raw_verify(&pubkey, &tbs, sig)?;
            let claims = strict(payload).ok_or("malformed")?;
            let Value::Map(m) = &claims else {
                return Err("malformed");
            };
            let text_key = |n: &str| {
                m.iter()
                    .find(|(k, _)| matches!(k, Value::Text(t) if t == n))
                    .map(|(_, v)| v)
            };
            let (Some(exp), Some(iat)) = (
                get(&claims, 4).and_then(as_int),
                get(&claims, 6).and_then(as_int),
            ) else {
                return Err("malformed");
            };
            let now = c["now"].as_i64().unwrap();
            if now > exp || iat > now + 60 {
                return Err("expired");
            }
            let Some(Value::Text(sub)) = get(&claims, 2) else {
                return Err("malformed");
            };
            if sub != c["cert_sub"].as_str().unwrap() {
                return Err("not_owner");
            }
            let Some(Value::Text(dev)) = text_key("device") else {
                return Err("malformed");
            };
            if dev != c["cert_device"].as_str().unwrap() {
                return Err("mismatch");
            }
            let Some(Value::Array(roles)) = text_key("roles") else {
                return Err("malformed");
            };
            if roles.is_empty()
                || !roles
                    .iter()
                    .all(|r| matches!(r, Value::Text(t) if t == "user" || t == "staff"))
            {
                return Err("malformed");
            }
            Ok(())
        })();
        match case["expect"]["result"].as_str().unwrap() {
            "allow" => assert_eq!(got, Ok(()), "{id}"),
            _ => assert_eq!(got, Err(case["expect"]["reason"].as_str().unwrap()), "{id}"),
        }
    }
}

#[test]
fn the_sealed_records_are_another_idps_and_match_their_certificates() {
    let records = load("records.json");
    let a = load("assertions.json");
    let idp = Key {
        ed25519: true,
        public: unhex(a["idp_public_key"].as_str().unwrap()),
    };
    let calls = load("calls.json");
    let reg = registry(&calls);
    for r in records["records"].as_array().unwrap() {
        let kid = unhex(r["kid"].as_str().unwrap());
        let Some(Value::Array(a)) = strict(&unb64(r["sealed"].as_str().unwrap())) else {
            panic!("sealed")
        };
        let [Value::Bytes(body), Value::Bytes(sig)] = &a[..] else {
            panic!("sealed shape")
        };
        raw_verify(
            &idp,
            &[b"cert-cache/1".as_slice(), &kid, body].concat(),
            sig,
        )
        .unwrap_or_else(|e| panic!("{}: {e}", r["stem"]));
        // the seal covers the kid: the same record under another kid does not verify
        assert!(
            raw_verify(
                &idp,
                &[b"cert-cache/1".as_slice(), &[0u8; 8], body].concat(),
                sig
            )
            .is_err()
        );
        let Some(Value::Array(rec)) = strict(body) else {
            panic!("record")
        };
        let [Value::Bool(ed), Value::Bytes(public), Value::Text(sub), ..] = &rec[..] else {
            panic!("record fields")
        };
        let leaf = &reg[&kid][0];
        let key = leaf_key(leaf).unwrap();
        assert_eq!((*ed, public), (key.ed25519, &key.public), "{}", r["stem"]);
        let cert = CertificateDer::from(leaf.clone());
        let c = EndEntityCert::try_from(&cert).unwrap();
        let uri = c.valid_uri_names().next().unwrap().to_owned();
        assert!(uri.contains(sub.as_str()), "{}: {uri} / {sub}", r["stem"]);
    }
}

// ---- streams -----------------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
enum StreamError {
    Malformed,
    Mismatch,
    Truncated,
    OutOfOrder,
    BadSignature,
}
impl StreamError {
    fn reason(&self) -> &'static str {
        match self {
            StreamError::Malformed => "malformed",
            StreamError::Mismatch => "mismatch",
            StreamError::Truncated => "truncated",
            StreamError::OutOfOrder => "out_of_order",
            StreamError::BadSignature => "bad_signature",
        }
    }
}
/// One item at a time from a CBOR sequence; `Err(Truncated)` when the bytes end inside an item.
fn next_item(buf: &[u8]) -> Result<(Value, &[u8], &[u8]), StreamError> {
    let mut cur = buf;
    let v: Value = ciborium::de::from_reader(&mut cur).map_err(|_| StreamError::Truncated)?;
    let used = &buf[..buf.len() - cur.len()];
    if enc(&v).as_deref() != Some(used) {
        return Err(StreamError::Malformed);
    }
    Ok((v, used, cur))
}
/// The stream's receiver, over a whole buffer: the header item (a COSE_Sign1 with protected {1 alg, 4 kid, -70000
/// chunk hash}), then chunks `[idx, final, data, sig]`. Returns the body when the final chunk verified.
fn verify_stream(
    key: &Key,
    media: &str,
    stream: &[u8],
    declared: &[u8],
    now: i64,
) -> Result<Vec<u8>, StreamError> {
    let (header, header_bytes, mut rest) = next_item(stream)?;
    // the header item travels twice, in `Stream-Header` and as the first item of the body; the two are the same bytes
    if header_bytes != declared {
        return Err(StreamError::Mismatch);
    }
    let Value::Array(h) = &header else {
        return Err(StreamError::Malformed);
    };
    let [
        Value::Bytes(prot),
        Value::Map(un),
        Value::Bytes(payload),
        Value::Bytes(sig),
    ] = &h[..]
    else {
        return Err(StreamError::Malformed);
    };
    if !un.is_empty() {
        return Err(StreamError::Malformed);
    }
    let p = strict(prot).ok_or(StreamError::Malformed)?;
    if get(&p, 1).and_then(as_int) != Some(-19)
        || get(&p, -70000).and_then(as_int) != Some(-16)
        || !key.ed25519
    {
        return Err(StreamError::Malformed);
    }
    let tbs = enc(&Value::Array(vec![
        text("Signature1"),
        bs(prot),
        bs(&[]),
        bs(payload),
    ]))
    .unwrap();
    raw_verify(key, &tbs, sig).map_err(|_| StreamError::BadSignature)?;
    let m = strict(payload).ok_or(StreamError::Malformed)?;
    // the media type's parameters are the signed header's
    let params: HashMap<&str, &str> = media
        .split(';')
        .skip(1)
        .filter_map(|s| s.trim().split_once('='))
        .collect();
    let (mode, kind, chunk) = (
        get_text(&m, -12),
        get_text(&m, -7),
        get(&m, -4).and_then(as_int).ok_or(StreamError::Malformed)?,
    );
    if params.get("mode") != Some(&mode.as_str())
        || params.get("kind") != Some(&kind.as_str())
        || params["chunk"].parse::<i64>().ok() != Some(chunk)
        || params["alg"] != "-19"
        || params["v"] != "1"
    {
        return Err(StreamError::Malformed);
    }
    if get_text(&m, -8) != "PUT"
        || get_text(&m, -9) != "/upload/golden"
        || now > get(&m, 4).and_then(as_int).ok_or(StreamError::Malformed)?
    {
        return Err(StreamError::Malformed);
    }
    let Some(Value::Bytes(sid)) = get(&m, -2) else {
        return Err(StreamError::Malformed);
    };
    let (hh, mut prev) = (sha(header_bytes), sha(header_bytes));
    let (mut idx, mut total, mut body) = (0i64, 0i64, Vec::new());
    loop {
        if rest.is_empty() {
            return Err(StreamError::Truncated);
        }
        let (item, _, r) = next_item(rest)?;
        rest = r;
        let Value::Array(c) = item else {
            return Err(StreamError::Malformed);
        };
        let [
            Value::Integer(i),
            Value::Bool(fin),
            Value::Bytes(data),
            Value::Bytes(csig),
        ] = &c[..]
        else {
            return Err(StreamError::Malformed);
        };
        if as_int(&Value::Integer(*i)) != Some(idx) {
            return Err(StreamError::OutOfOrder);
        }
        if data.len() as i64 > chunk || (kind == "bytes" && !fin && data.len() as i64 != chunk) {
            return Err(StreamError::Malformed);
        }
        total += data.len() as i64;
        if mode == "single" {
            // one signature: the header holds the length and the digest, the chunk carries no signature
            let Some(Value::Bytes(digest)) = get(&m, -13) else {
                return Err(StreamError::Malformed);
            };
            if !fin || !csig.is_empty() || Some(total) != get(&m, -11).and_then(as_int) {
                return Err(StreamError::Malformed);
            }
            if sha(data) != *digest {
                return Err(StreamError::BadSignature);
            }
        } else {
            let mut pl = sid.clone();
            pl.extend((idx as u64).to_be_bytes());
            pl.push(u8::from(*fin));
            pl.extend(&prev);
            pl.extend(sha(data));
            if *fin {
                pl.extend((total as u64).to_be_bytes());
            }
            let tbs = enc(&Value::Array(vec![
                text("AnotherStreamChunk/1"),
                bs(&hh),
                bs(&[]),
                bs(&pl),
            ]))
            .unwrap();
            raw_verify(key, &tbs, csig).map_err(|_| StreamError::BadSignature)?;
            prev = sha(csig);
        }
        body.extend(data);
        idx += 1;
        if *fin {
            return if rest.is_empty() {
                Ok(body)
            } else {
                Err(StreamError::Malformed)
            };
        }
    }
}
fn get_text(m: &Value, k: i64) -> String {
    match get(m, k) {
        Some(Value::Text(t)) => t.clone(),
        _ => String::new(),
    }
}

#[test]
fn the_signed_streams() {
    let s = load("streams.json");
    let calls = load("calls.json");
    let reg = registry(&calls);
    let kid = unhex(s["kid"].as_str().unwrap());
    let key = leaf_key(&reg[&kid][0]).unwrap();
    let now = s["now"].as_i64().unwrap();
    let ok = |name: &str| -> (Vec<u8>, String) {
        (
            unb64(s[name]["stream"].as_str().unwrap()),
            s[name]["media_type"].as_str().unwrap().into(),
        )
    };
    let hdr = |name: &str| unb64(s["stream_headers"][name].as_str().unwrap());
    let (honest, media) = ok("honest");
    assert_eq!(
        verify_stream(&key, &media, &honest, &hdr("honest"), now).unwrap(),
        unb64(s["honest"]["body"].as_str().unwrap())
    );
    let (empty, media) = ok("empty");
    assert_eq!(
        verify_stream(&key, &media, &empty, &hdr("empty"), now).unwrap(),
        Vec::<u8>::new()
    );
    let (events, media) = ok("events");
    let body = verify_stream(&key, &media, &events, &hdr("events"), now).unwrap();
    assert_eq!(
        String::from_utf8(body).unwrap(),
        s["events"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e.as_str().unwrap())
            .collect::<String>()
    );
    let (single, media) = ok("single");
    assert_eq!(
        verify_stream(&key, &media, &single, &hdr("single"), now).unwrap(),
        unb64(s["single"]["body"].as_str().unwrap())
    );
    // the media type must agree with the signed header
    assert_eq!(
        verify_stream(
            &key,
            &media.replace("single", "sig"),
            &single,
            &hdr("single"),
            now
        ),
        Err(StreamError::Malformed)
    );
    let (_, honest_media) = ok("honest");
    for n in s["negatives"].as_array().unwrap() {
        let got = verify_stream(
            &key,
            &honest_media,
            &unb64(n["stream"].as_str().unwrap()),
            &unb64(n["stream_header"].as_str().unwrap()),
            now,
        );
        assert_eq!(
            got.as_ref().map_err(StreamError::reason),
            Err(n["expect"].as_str().unwrap()),
            "{}",
            n["id"]
        );
    }
    // past `exp`
    assert_eq!(
        verify_stream(&key, &honest_media, &honest, &hdr("honest"), now + 601),
        Err(StreamError::Malformed)
    );
}

/// RFC 8785 for the samples of `envelope-p.json`: integers (one above 2^53 prints as the double it rounds to) and plain
/// fractions, no exponents. Keys sort by UTF-16 code
/// units. It sorts itself, so it does not depend on whether serde_json keeps the order of the input.
fn jcs(v: &J) -> String {
    match v {
        J::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort_by_key(|k| k.encode_utf16().collect::<Vec<u16>>());
            let items: Vec<String> = keys
                .into_iter()
                .map(|k| format!("{}:{}", serde_json::to_string(k).unwrap(), jcs(&m[k])))
                .collect();
            format!("{{{}}}", items.join(","))
        }
        J::Array(a) => format!("[{}]", a.iter().map(jcs).collect::<Vec<_>>().join(",")),
        J::Number(n) => {
            const EXACT: u64 = 1 << 53;
            // an integer above 2^53 is not a double: RFC 8785 prints the double it rounds to (below 1e21, as digits)
            if let Some(i) = n.as_i64().filter(|i| i.unsigned_abs() > EXACT) {
                format!("{}", i as f64 as i128)
            } else if let Some(u) = n.as_u64().filter(|u| *u > EXACT) {
                format!("{}", u as f64 as u128)
            } else {
                n.to_string()
            }
        }
        other => serde_json::to_string(other).unwrap(),
    }
}

/// ADR-0034, "the bytes of `p`": `p` is the SHA-256 of the deterministic CBOR array
/// `[agent, content_sha256, msg, props_sha256, thread]`, with the two inner hashes taken over the JSON as it arrived.
/// This recomputes every field of `envelope-p.json` from its inputs, and checks that the honest envelopes of
/// `calls.json` carry the `p` of their case.
#[test]
fn the_bytes_of_p_are_computed_from_the_chat_values() {
    let v = load("envelope-p.json");
    let order: Vec<&str> = v["order"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap())
        .collect();
    assert_eq!(
        order,
        ["agent", "content_sha256", "msg", "props_sha256", "thread"]
    );
    let mut ps = HashMap::new();
    for c in v["cases"].as_array().unwrap() {
        let id = c["id"].as_str().unwrap();
        let content_jcs = jcs(&c["content"]);
        let props_jcs = jcs(&c["forwardedProps"]);
        assert_eq!(content_jcs, c["content_jcs"].as_str().unwrap(), "{id}");
        assert_eq!(props_jcs, c["props_jcs"].as_str().unwrap(), "{id}");
        let (ch, ph) = (sha(content_jcs.as_bytes()), sha(props_jcs.as_bytes()));
        assert_eq!(hex_of(&ch), c["content_sha256"].as_str().unwrap(), "{id}");
        assert_eq!(hex_of(&ph), c["props_sha256"].as_str().unwrap(), "{id}");
        let arr = Value::Array(vec![
            text(c["agent"].as_str().unwrap()),
            bs(&ch),
            text(c["msg"].as_str().unwrap()),
            bs(&ph),
            text(c["thread"].as_str().unwrap()),
        ]);
        let cbor = enc(&arr).unwrap();
        assert_eq!(hex_of(&cbor), c["cbor"].as_str().unwrap(), "{id}");
        assert!(
            strict(&cbor).is_some(),
            "{id}: the array is its own deterministic form"
        );
        let p = sha(&cbor);
        assert_eq!(p.len(), 32);
        assert_eq!(hex_of(&p), c["p"].as_str().unwrap(), "{id}");
        ps.insert(id.to_string(), p);
    }
    assert_eq!(ps.len(), 5);
    // the honest envelopes carry the p of their case
    let calls = load("calls.json");
    for (case, id) in [("C1", "plain"), ("D1", "float-props")] {
        let c = calls["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == case)
            .unwrap();
        let env = unb64(c["headers"]["Prompt-User-Signature"].as_str().unwrap());
        let m = parse(&env, true).unwrap();
        assert_eq!(m.payload.as_ref(), Some(&ps[id]), "{case}");
    }
}

//! The reference verifier of ADR-0033 (the cloud path) and ADR-0034 (the device path and the turn
//! signature), as amended on 2026-11-25: the shared prompt-signature test vectors in
//! `docs/adr/vectors/prompt-signatures/` verify, and each negative is refused with its reason.
//!
//! This is a reference for the vectors, not the verifier service (the verifier service): it follows
//! the steps in the order the vectors' README gives, so that every implementation (the verifier,
//! the orchestrator, the apps, adam) tests against the same bytes. Everything it reads is test-only.

use std::{cell::Cell, fs, path::PathBuf};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ring::signature::{ECDSA_P256_SHA256_FIXED, ED25519, Ed25519KeyPair, UnparsedPublicKey};
use rustls_pki_types::{CertificateDer, UnixTime};
use serde_json::{Map, Value};
use webpki::{
    BorrowedCertRevocationList, CertRevocationList, EndEntityCert, ExpirationPolicy,
    ExtendedKeyUsageValidator, KeyPurposeId, KeyPurposeIdIter, KeyUsage,
    RequiredEkuNotFoundContext, RevocationCheckDepth, RevocationOptionsBuilder,
    UnknownStatusPolicy,
};

/// A dotted OID as the content bytes of its DER encoding (what webpki compares).
fn oid_content(dotted: &str) -> Vec<u8> {
    let arcs: Vec<u64> = dotted.split('.').map(|a| a.parse().unwrap()).collect();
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

/// The leaf must name exactly the use's OID (one use per certificate); a CA certificate may name
/// none. webpki asks the validator of every certificate of the path, the leaf first.
struct OneUseLeaf {
    required: &'static [u8],
    leaf_checked: Cell<bool>,
}

impl OneUseLeaf {
    fn new(dotted: &str) -> Self {
        OneUseLeaf {
            // A test: leaking the few bytes gives webpki the 'static slice its error type holds.
            required: Box::leak(oid_content(dotted).into_boxed_slice()),
            leaf_checked: Cell::new(false),
        }
    }
}

impl ExtendedKeyUsageValidator for OneUseLeaf {
    fn validate(&self, iter: KeyPurposeIdIter<'_, '_>) -> Result<(), webpki::Error> {
        let is_leaf = !self.leaf_checked.replace(true);
        let mut present = Vec::new();
        let mut ours = false;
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

fn vectors_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/adr/vectors/prompt-signatures")
}

fn load(name: &str) -> Value {
    let path = vectors_dir().join(name);
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let value: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{name}: {e}"));
    assert_eq!(
        value["test_only"],
        Value::Bool(true),
        "{name} must say test_only"
    );
    value
}

fn b64u(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

fn sha256_b64u(data: &[u8]) -> String {
    b64u(ring::digest::digest(&ring::digest::SHA256, data).as_ref())
}

fn time(secs: u64) -> UnixTime {
    UnixTime::since_unix_epoch(std::time::Duration::from_secs(secs))
}

/// RFC 8785 for the values the vectors hold. Numbers are integers or fractions serde_json prints
/// as ECMAScript does (no exponent); anything else is refused rather than guessed.
fn jcs(value: &Value) -> String {
    match value {
        Value::Null | Value::Bool(_) | Value::String(_) => value.to_string(),
        Value::Number(n) => {
            let text = n.to_string();
            assert!(
                !text.contains(['e', 'E']),
                "the reference JCS prints no exponent: {text}"
            );
            text
        }
        Value::Array(items) => format!("[{}]", items.iter().map(jcs).collect::<Vec<_>>().join(",")),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            let members: Vec<String> = keys
                .into_iter()
                .map(|k| format!("{}:{}", Value::String(k.clone()), jcs(&map[k])))
                .collect();
            format!("{{{}}}", members.join(","))
        }
    }
}

/// The pinned trust: the root and the two intermediates (workload and devices), and each
/// intermediate's CRL.
struct Trust {
    root: CertificateDer<'static>,
    workload: CertificateDer<'static>,
    devices: CertificateDer<'static>,
    workload_crl: Vec<u8>,
    devices_crl: Vec<u8>,
}

fn der_b64(v: &Value) -> Vec<u8> {
    STANDARD.decode(v.as_str().unwrap()).unwrap()
}

impl Trust {
    fn load() -> Self {
        let v1 = load("v1-chain.json");
        Trust {
            root: CertificateDer::from(der_b64(&v1["root"]["der_b64"])),
            workload: CertificateDer::from(der_b64(&v1["intermediates"]["workload"]["der_b64"])),
            devices: CertificateDer::from(der_b64(&v1["intermediates"]["devices"]["der_b64"])),
            workload_crl: der_b64(&v1["crls"]["workload"]["der_b64"]),
            devices_crl: der_b64(&v1["crls"]["devices"]["der_b64"]),
        }
    }
}

struct Config {
    gateway_aud: String,
    api_aud: String,
    orchestrator_san: String,
    adam_san: String,
    person_san_prefix: String,
    eku_prompt: String,
    eku_turn: String,
    signing_clients: Vec<String>,
    kinds: Vec<String>,
    person_algs: Vec<String>,
    window_before: i64,
    window_after: i64,
    iat_skew: i64,
    max_lifetime: i64,
    device_lifetime: i64,
    turn_before: i64,
    turn_after: i64,
    crl_max_age: i64,
}

impl Config {
    fn from(calls: &Value) -> Self {
        let c = &calls["config"];
        let s = |k: &str| c[k].as_str().unwrap().to_owned();
        let i = |v: &Value| v.as_i64().unwrap();
        let list = |k: &str| -> Vec<String> {
            c[k].as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect()
        };
        Config {
            gateway_aud: s("gateway_aud"),
            api_aud: s("api_aud"),
            orchestrator_san: s("orchestrator_uri_san"),
            adam_san: s("adam_uri_san"),
            person_san_prefix: s("person_san_prefix"),
            eku_prompt: s("eku_prompt"),
            eku_turn: s("eku_turn"),
            signing_clients: list("signing_clients"),
            kinds: list("person_kinds"),
            person_algs: list("person_algs"),
            window_before: i(&c["envelope_window_s"]["before"]),
            window_after: i(&c["envelope_window_s"]["after"]),
            iat_skew: i(&c["statement_iat_skew_s"]),
            max_lifetime: i(&c["statement_max_lifetime_s"]),
            device_lifetime: i(&c["device_envelope_max_lifetime_s"]),
            turn_before: i(&c["turn_window_s"]["before"]),
            turn_after: i(&c["turn_window_s"]["after"]),
            crl_max_age: i(&c["crl_max_age_s"]),
        }
    }
}

/// The key registry the identity provider keeps: `kid` to the registered chain, leaf first.
struct Registry {
    entries: Vec<(String, Vec<CertificateDer<'static>>)>,
}

impl Registry {
    fn from(calls: &Value, patch: &Value) -> Self {
        let chain = |v: &Value| -> Vec<CertificateDer<'static>> {
            v.as_array()
                .unwrap()
                .iter()
                .map(|c| CertificateDer::from(der_b64(c)))
                .collect()
        };
        let entries = calls["key_registry"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                let kid = e["kid"].as_str().unwrap().to_owned();
                let patched = patch.get(&kid).unwrap_or(&e["chain"]);
                (kid, chain(patched))
            })
            .collect();
        Registry { entries }
    }

    fn resolve(&self, kid: &str) -> Option<&[CertificateDer<'static>]> {
        self.entries
            .iter()
            .find(|(k, _)| k == kid)
            .map(|(_, chain)| chain.as_slice())
    }
}

/// What the verifier knows besides the headers: its clock, the run (from Authorino's lease for
/// `X-Run-Id`), when it fetched the CRLs, and the replay store.
struct Context {
    now: i64,
    run_id: String,
    run_person: String,
    crl_fetched_at: i64,
    seen: Vec<Value>,
    registry_patch: Value,
}

impl Context {
    fn merged(defaults: &Value, overrides: &Value) -> Self {
        let mut map: Map<String, Value> = defaults.as_object().unwrap().clone();
        for (k, v) in overrides.as_object().unwrap() {
            map.insert(k.clone(), v.clone());
        }
        Context {
            now: map["now"].as_i64().unwrap(),
            run_id: map["run_id"].as_str().unwrap().to_owned(),
            run_person: map["run_person"].as_str().unwrap().to_owned(),
            crl_fetched_at: map["crl_fetched_at"].as_i64().unwrap(),
            seen: map["seen"].as_array().unwrap().clone(),
            registry_patch: map
                .get("registry_patch")
                .cloned()
                .unwrap_or(Value::Object(Map::new())),
        }
    }

    /// The replay store's entries of `kind` whose members equal `fields`.
    fn seen_with(&self, kind: &str, fields: &[(&str, &str)]) -> impl Iterator<Item = &Value> {
        let kind = kind.to_owned();
        let fields: Vec<(String, String)> = fields
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        self.seen.iter().filter(move |s| {
            s["kind"].as_str() == Some(kind.as_str())
                && fields.iter().all(|(k, v)| s[k.as_str()] == v.as_str())
        })
    }
}

/// The model request the headers came with (Authorino passes its method, path and body).
struct Request {
    method: String,
    path: String,
    body: Vec<u8>,
}

impl Request {
    fn from(case: &Value) -> Self {
        let r = &case["request"];
        Request {
            method: r["method"].as_str().unwrap().to_owned(),
            path: r["path"].as_str().unwrap().to_owned(),
            body: r["body"].as_str().unwrap().as_bytes().to_vec(),
        }
    }
}

type Reason = &'static str;

fn decode_segment(text: &str) -> Result<Vec<u8>, Reason> {
    URL_SAFE_NO_PAD.decode(text).map_err(|_| "malformed")
}

/// A segment that must be the RFC 8785 form of an object with exactly `members`.
fn canonical_segment(text: &str, members: &[&str]) -> Result<Value, Reason> {
    let raw = decode_segment(text)?;
    let value: Value = serde_json::from_slice(&raw).map_err(|_| "malformed")?;
    let map = value.as_object().ok_or("malformed")?;
    if jcs(&value).as_bytes() != raw.as_slice()
        || map.len() != members.len()
        || !members.iter().all(|m| map.contains_key(*m))
    {
        return Err("malformed");
    }
    Ok(value)
}

fn str_of<'a>(v: &'a Value, key: &str) -> Result<&'a str, Reason> {
    v[key].as_str().ok_or("malformed")
}

fn int_of(v: &Value, key: &str) -> Result<i64, Reason> {
    v[key].as_i64().ok_or("malformed")
}

fn chain_error(e: webpki::Error) -> Reason {
    match e {
        webpki::Error::CertExpired { .. } | webpki::Error::CertNotValidYet { .. } => "expired",
        webpki::Error::CertRevoked => "revoked",
        webpki::Error::CrlExpired { .. } | webpki::Error::UnknownRevocationStatus => "crl_stale",
        _ => "bad_chain",
    }
}

// ---- a minimal DER reader: the certificate's serial and public key ------------------------------

/// One TLV of `buf`: its tag, its content and what follows it.
fn der_tlv(buf: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = buf.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (len, rest) = if first < 0x80 {
        (usize::from(first), rest)
    } else {
        let n = usize::from(first & 0x7f);
        let (len_bytes, rest) = rest.split_at_checked(n)?;
        (
            len_bytes
                .iter()
                .fold(0usize, |a, b| (a << 8) | usize::from(*b)),
            rest,
        )
    };
    let (content, rest) = rest.split_at_checked(len)?;
    Some((tag, content, rest))
}

/// What the verifier takes from a leaf: its serial (the `kid`, minimal big-endian bytes) and its
/// public key (kind, raw bytes).
struct LeafKey {
    serial: Vec<u8>,
    ed25519: bool,
    public: Vec<u8>,
}

fn leaf_key(der: &[u8]) -> Option<LeafKey> {
    let (_, cert, _) = der_tlv(der)?;
    let (_, tbs, _) = der_tlv(cert)?;
    let mut fields = tbs;
    let (tag, content, rest) = der_tlv(fields)?;
    if tag == 0xa0 {
        fields = rest; // the optional version
    } else {
        let _ = content;
    }
    let (_, serial, rest) = der_tlv(fields)?;
    let serial = match serial {
        [0, tail @ ..] if !tail.is_empty() => tail.to_vec(),
        other => other.to_vec(),
    };
    // signature alg, issuer, validity, subject, then the SubjectPublicKeyInfo
    let mut rest = rest;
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
    Some(LeafKey {
        serial,
        ed25519,
        public: bits.get(1..)?.to_vec(),
    })
}

fn jws_verify(key: &LeafKey, alg: &str, input: &[u8], signature: &[u8]) -> Result<(), Reason> {
    let algorithm: &dyn ring::signature::VerificationAlgorithm = match (alg, key.ed25519) {
        ("EdDSA", true) => &ED25519,
        ("ES256", false) => &ECDSA_P256_SHA256_FIXED,
        _ => return Err("malformed"),
    };
    UnparsedPublicKey::new(algorithm, &key.public)
        .verify(input, signature)
        .map_err(|_| "bad_signature")
}

// ---- the one key step -----------------------------------------------------------------------

/// What a person's prompt or turn certificate says: its ONE URI SAN is
/// `urn:another:person:<sub>:<kind>:<device>` (ADR-0034, amended for rows 29 and 30), with the kind one
/// of `phone`, `desktop` and `web`. The verifier reads all three from the SAN, never from the CN.
#[derive(Debug, PartialEq)]
struct PersonSan {
    sub: String,
    kind: String,
    device: String,
}

fn parse_person_san(cfg: &Config, uri: &str) -> Option<PersonSan> {
    let rest = uri.strip_prefix(cfg.person_san_prefix.as_str())?;
    let [sub, kind, device] = rest.split(':').collect::<Vec<_>>()[..] else {
        return None;
    };
    if sub.is_empty() || device.is_empty() || !cfg.kinds.iter().any(|k| k == kind) {
        return None;
    }
    Some(PersonSan {
        sub: sub.to_owned(),
        kind: kind.to_owned(),
        device: device.to_owned(),
    })
}

/// Whose certificate must sign.
enum Signer<'a> {
    /// The cloud orchestrator: the workload intermediate, its URI SAN, a prompt-signing leaf.
    Orchestrator,
    /// Cloud adam: the workload intermediate, its URI SAN, a turn-signing leaf.
    CloudAdam,
    /// A person's device: the devices intermediate, the person named by the URI SAN, with the use.
    Person(&'a str, Use),
}

#[derive(Clone, Copy)]
enum Use {
    Prompt,
    Turn,
}

/// The verifier's one key step, for every signature on both paths: the `kid` is registered; the
/// registered chain is valid at the call's time and at the signature's `iat`, through the pinned
/// intermediate of the signer's class, to the pinned root, with exactly the use's EKU; its URI SAN
/// is the signer's; the CRL is fresh and does not list it; the signature verifies.
#[allow(clippy::too_many_arguments)]
fn certified(
    cfg: &Config,
    trust: &Trust,
    registry: &Registry,
    ctx: &Context,
    kid: &str,
    signer: &Signer<'_>,
    alg: &str,
    iat: i64,
    input: &[u8],
    signature: &[u8],
) -> Result<(), Reason> {
    let chain = registry.resolve(kid).ok_or("unknown_key")?;
    let [leaf_der, intermediate, ..] = chain else {
        return Err("bad_chain");
    };
    let key = leaf_key(leaf_der).ok_or("bad_chain")?;
    if b64u(&key.serial) != kid {
        return Err("bad_chain");
    }
    let (eku, pinned, crl_der) = match signer {
        Signer::Orchestrator => (&cfg.eku_prompt, &trust.workload, &trust.workload_crl),
        Signer::CloudAdam => (&cfg.eku_turn, &trust.workload, &trust.workload_crl),
        Signer::Person(_, Use::Prompt) => (&cfg.eku_prompt, &trust.devices, &trust.devices_crl),
        Signer::Person(_, Use::Turn) => (&cfg.eku_turn, &trust.devices, &trust.devices_crl),
    };
    let leaf = EndEntityCert::try_from(leaf_der).map_err(|_| "bad_chain")?;
    let anchors = [webpki::anchor_from_trusted_cert(&trust.root).expect("the pinned root")];
    let algs = [webpki::ring::ED25519];
    let at_times = [
        u64::try_from(ctx.now).map_err(|_| "malformed")?,
        u64::try_from(iat).map_err(|_| "malformed")?,
    ];
    for at in at_times {
        leaf.verify_for_usage(
            &algs,
            &anchors,
            &chain[1..],
            time(at),
            OneUseLeaf::new(eku),
            None,
            None,
        )
        .map_err(chain_error)?;
    }
    if intermediate.as_ref() != pinned.as_ref() {
        return Err("bad_chain");
    }
    let uris: Vec<&str> = leaf.valid_uri_names().collect();
    match signer {
        Signer::Orchestrator if !uris.contains(&cfg.orchestrator_san.as_str()) => {
            return Err("bad_chain");
        }
        Signer::CloudAdam if !uris.contains(&cfg.adam_san.as_str()) => return Err("bad_chain"),
        Signer::Person(owner, _) => {
            let [uri] = uris[..] else {
                return Err("bad_chain");
            };
            let named = parse_person_san(cfg, uri).ok_or("bad_chain")?;
            // The web is ES256 only (row 29): a web certificate whose key is not P-256 does not qualify.
            if named.kind == "web" && key.ed25519 {
                return Err("bad_chain");
            }
            if named.sub != *owner {
                return Err("not_owner");
            }
        }
        _ => {}
    }
    if ctx.now - ctx.crl_fetched_at > cfg.crl_max_age {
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
        &chain[1..],
        time(at_times[0]),
        OneUseLeaf::new(eku),
        Some(revocation),
        None,
    )
    .map_err(chain_error)?;
    jws_verify(&key, alg, input, signature)
}

// ---- the prompt: statement and envelope -------------------------------------------------------

/// The members of the person's payload (system ADR 0087, amended by ADR-0034).
const PERSON_MEMBERS: [&str; 4] = ["aud", "iat", "nonce", "p"];
/// The members of the orchestrator's statement.
const STATEMENT_MEMBERS: [&str; 11] = [
    "a2a",
    "agent",
    "aud",
    "azp",
    "content_sha256",
    "env_sha256",
    "iat",
    "jti",
    "src",
    "sub",
    "thread",
];

/// What the prompt steps hand the turn step and the replay step.
struct Prompt {
    /// The statement's `jti` (cloud) or the envelope's `nonce` (device): what the turn binds.
    binding: String,
    /// True on the cloud path (a statement), false on the device path.
    cloud: bool,
    statement_jti: Option<String>,
    envelope: Option<(String, String)>,
}

/// The person's envelope, one step for both paths: header `{alg, kid}`, payload attached
/// `{aud, iat, nonce, p}`, the certificate of `owner` with the prompt use, `iat` in `window`.
/// Returns the envelope's (`kid`, `nonce`).
#[allow(clippy::too_many_arguments)]
fn person_envelope(
    cfg: &Config,
    trust: &Trust,
    registry: &Registry,
    ctx: &Context,
    envelope: &str,
    aud: &str,
    owner: &str,
    window: (i64, i64),
) -> Result<(String, String), Reason> {
    let parts: Vec<&str> = envelope.split('.').collect();
    let [eh, ep, es] = parts[..] else {
        return Err("malformed");
    };
    if ep.is_empty() {
        return Err("malformed");
    }
    let header = canonical_segment(eh, &["alg", "kid"])?;
    let payload = canonical_segment(ep, &PERSON_MEMBERS)?;
    let alg = str_of(&header, "alg")?;
    if !cfg.person_algs.iter().any(|a| a == alg) {
        return Err("malformed");
    }
    if str_of(&payload, "aud")? != aud {
        return Err("mismatch");
    }
    let kid = str_of(&header, "kid")?;
    let nonce = str_of(&payload, "nonce")?;
    let iat = int_of(&payload, "iat")?;
    let signature = decode_segment(es)?;
    let input = format!("{eh}.{ep}");
    certified(
        cfg,
        trust,
        registry,
        ctx,
        kid,
        &Signer::Person(owner, Use::Prompt),
        alg,
        iat,
        input.as_bytes(),
        &signature,
    )?;
    if iat < window.0 || iat > window.1 {
        return Err("expired");
    }
    Ok((kid.to_owned(), nonce.to_owned()))
}

/// ADR-0033 steps 1 to 3: the statement, its claims and the envelope it names.
fn cloud_prompt(
    cfg: &Config,
    trust: &Trust,
    registry: &Registry,
    statement: &str,
    envelope: Option<&str>,
    ctx: &Context,
) -> Result<Prompt, Reason> {
    // 1. The statement: header {alg, kid}, its payload, the orchestrator's certificate, the signature.
    let parts: Vec<&str> = statement.split('.').collect();
    let [h, p, s] = parts[..] else {
        return Err("malformed");
    };
    let header = canonical_segment(h, &["alg", "kid"])?;
    let payload = canonical_segment(p, &STATEMENT_MEMBERS)?;
    let signature = decode_segment(s)?;
    if str_of(&header, "alg")? != "EdDSA" {
        return Err("malformed");
    }
    let iat = int_of(&payload, "iat")?;
    let input = format!("{h}.{p}");
    certified(
        cfg,
        trust,
        registry,
        ctx,
        str_of(&header, "kid")?,
        &Signer::Orchestrator,
        "EdDSA",
        iat,
        input.as_bytes(),
        &signature,
    )?;

    // 2. The statement's claims: no exp, its lifetime is iat + 24 h (the certificate's end is the
    //    chain check above).
    if str_of(&payload, "aud")? != cfg.gateway_aud {
        return Err("mismatch");
    }
    if iat > ctx.now + cfg.iat_skew || ctx.now > iat + cfg.max_lifetime {
        return Err("expired");
    }
    let sub = str_of(&payload, "sub")?;
    if sub != ctx.run_person {
        return Err("mismatch");
    }
    let jti = str_of(&payload, "jti")?;
    let azp = str_of(&payload, "azp")?;

    // 3. The person's envelope, required from a signing client.
    let mut envelope_ids = None;
    if cfg.signing_clients.iter().any(|c| c == azp) || envelope.is_some() {
        let envelope = envelope.ok_or("missing")?;
        let env_sha = payload["env_sha256"].as_str().ok_or("missing")?;
        if sha256_b64u(envelope.as_bytes()) != env_sha {
            return Err("mismatch");
        }
        let window = (iat - cfg.window_before, iat + cfg.window_after);
        envelope_ids = Some(person_envelope(
            cfg,
            trust,
            registry,
            ctx,
            envelope,
            &cfg.api_aud,
            sub,
            window,
        )?);
    }
    Ok(Prompt {
        binding: jti.to_owned(),
        cloud: true,
        statement_jti: Some(jti.to_owned()),
        envelope: envelope_ids,
    })
}

/// ADR-0034 step 3D: the device path's envelope, signed for the gateway.
fn device_prompt(
    cfg: &Config,
    trust: &Trust,
    registry: &Registry,
    envelope: &str,
    ctx: &Context,
) -> Result<Prompt, Reason> {
    let window = (ctx.now - cfg.device_lifetime, ctx.now + cfg.iat_skew);
    let (kid, nonce) = person_envelope(
        cfg,
        trust,
        registry,
        ctx,
        envelope,
        &cfg.gateway_aud,
        &ctx.run_person,
        window,
    )?;
    Ok(Prompt {
        binding: nonce.clone(),
        cloud: false,
        statement_jti: None,
        envelope: Some((kid, nonce)),
    })
}

// ---- the turn signature ------------------------------------------------------------------------

/// What the verifier rebuilds into the turn signature's signing input: the RFC 8785 form of
/// `{body_sha256, method, path, prompt_jti, run}`.
fn turn_binding(request: &Request, run: &str, prompt_jti: &str) -> String {
    let mut map = Map::new();
    map.insert(
        "body_sha256".into(),
        Value::String(sha256_b64u(&request.body)),
    );
    map.insert("method".into(), Value::String(request.method.clone()));
    map.insert("path".into(), Value::String(request.path.clone()));
    map.insert("prompt_jti".into(), Value::String(prompt_jti.to_owned()));
    map.insert("run".into(), Value::String(run.to_owned()));
    jcs(&Value::Object(map))
}

/// ADR-0034 step 5: adam's signature of this model request. The wire form is `header.payload.sig`
/// with the payload `{iat, nonce}`; the signed bytes add the rebuilt binding as a third segment.
fn turn_signature(
    cfg: &Config,
    trust: &Trust,
    registry: &Registry,
    turn: Option<&str>,
    request: &Request,
    ctx: &Context,
    prompt: &Prompt,
) -> Result<(), Reason> {
    let turn = turn.ok_or("missing")?;
    let parts: Vec<&str> = turn.split('.').collect();
    let [h, p, s] = parts[..] else {
        return Err("malformed");
    };
    let header = canonical_segment(h, &["alg", "kid"])?;
    let payload = canonical_segment(p, &["iat", "nonce"])?;
    if str_of(&header, "alg")? != "EdDSA" {
        return Err("malformed");
    }
    let kid = str_of(&header, "kid")?;
    let signature = decode_segment(s)?;
    let iat = int_of(&payload, "iat")?;
    let nonce = str_of(&payload, "nonce")?;

    // The key: the path decides the class. A cloud call takes cloud adam's certificate, a device
    // call the run's person's turn certificate.
    let signer = if prompt.cloud {
        Signer::CloudAdam
    } else {
        Signer::Person(&ctx.run_person, Use::Turn)
    };
    let binding = turn_binding(request, &ctx.run_id, &prompt.binding);
    let input = format!("{h}.{p}.{}", b64u(binding.as_bytes()));
    certified(
        cfg,
        trust,
        registry,
        ctx,
        kid,
        &signer,
        "EdDSA",
        iat,
        input.as_bytes(),
        &signature,
    )?;

    if iat < ctx.now - cfg.turn_before || iat > ctx.now + cfg.turn_after {
        return Err("expired");
    }
    if ctx
        .seen_with("turn", &[("kid", kid), ("nonce", nonce)])
        .next()
        .is_some()
    {
        return Err("replayed");
    }
    Ok(())
}

/// ADR-0033's cloud steps and ADR-0034's device step and turn signature, in the order of the
/// vectors' README.
fn verify(
    cfg: &Config,
    trust: &Trust,
    registry: &Registry,
    headers: &Value,
    request: &Request,
    ctx: &Context,
) -> Result<(), Reason> {
    // 0. The path: a statement is the cloud's, an envelope alone the device's, neither is missing.
    let envelope = headers["Prompt-User-Signature"].as_str();
    let prompt = match headers["Prompt-Statement"].as_str() {
        Some(statement) => cloud_prompt(cfg, trust, registry, statement, envelope, ctx)?,
        None => device_prompt(cfg, trust, registry, envelope.ok_or("missing")?, ctx)?,
    };

    // 4. Replay: a statement jti or an envelope (kid, nonce) first seen with another run.
    let other_run = |seen: &Value| seen["run"].as_str() != Some(ctx.run_id.as_str());
    if let Some(jti) = &prompt.statement_jti
        && ctx
            .seen_with("statement_jti", &[("value", jti)])
            .any(other_run)
    {
        return Err("replayed");
    }
    if let Some((kid, nonce)) = &prompt.envelope
        && ctx
            .seen_with("envelope", &[("kid", kid), ("nonce", nonce)])
            .any(other_run)
    {
        return Err("replayed");
    }

    // 5. The turn signature.
    turn_signature(
        cfg,
        trust,
        registry,
        headers["Turn-Signature"].as_str(),
        request,
        ctx,
        &prompt,
    )
}

// ---- the tests --------------------------------------------------------------------------------

#[test]
fn v1_every_registered_leaf_chains_through_its_pinned_intermediate_with_its_one_use() {
    let v1 = load("v1-chain.json");
    let trust = Trust::load();
    let calls = load("calls.json");
    let cfg = Config::from(&calls);
    let anchors = [webpki::anchor_from_trusted_cert(&trust.root).unwrap()];
    let now = u64::try_from(calls["context_defaults"]["now"].as_i64().unwrap()).unwrap();
    for (name, leaf) in v1["leaves"].as_object().unwrap() {
        let leaf_der = CertificateDer::from(der_b64(&leaf["der_b64"]));
        let intermediate = match leaf["intermediate"].as_str().unwrap() {
            "workload" => trust.workload.clone(),
            _ => trust.devices.clone(),
        };
        let eku = match leaf["eku"].as_str().unwrap() {
            "prompt" => &cfg.eku_prompt,
            _ => &cfg.eku_turn,
        };
        let cert = EndEntityCert::try_from(&leaf_der).unwrap();
        let outcome = cert
            .verify_for_usage(
                &[webpki::ring::ED25519],
                &anchors,
                &[intermediate],
                time(now),
                OneUseLeaf::new(eku),
                None,
                None,
            )
            .map(|_| ());
        // `device-expired` is past its seven days: the only leaf that must not chain at `now`.
        assert_eq!(
            outcome.is_ok(),
            name != "device-expired",
            "{name}: {outcome:?}"
        );
        let uris: Vec<&str> = cert.valid_uri_names().collect();
        assert_eq!(
            uris,
            leaf["uri_sans"]
                .as_array()
                .unwrap()
                .iter()
                .map(|u| u.as_str().unwrap())
                .collect::<Vec<_>>(),
            "{name}'s URI SANs"
        );
        let key = leaf_key(leaf_der.as_ref()).unwrap();
        assert_eq!(
            b64u(&key.serial),
            leaf["kid"].as_str().unwrap(),
            "{name}'s kid"
        );
        assert_eq!(
            hex(&key.serial),
            format!("{:0>4}", leaf["serial_hex"].as_str().unwrap()),
            "{name}'s serial"
        );
        // One use per certificate: the other OID is refused.
        let other = if eku == &cfg.eku_prompt {
            &cfg.eku_turn
        } else {
            &cfg.eku_prompt
        };
        if name != "device-expired" {
            assert!(
                cert.verify_for_usage(
                    &[webpki::ring::ED25519],
                    &anchors,
                    &[CertificateDer::from(der_b64(
                        &v1["intermediates"][leaf["intermediate"].as_str().unwrap()]["der_b64"]
                    ))],
                    time(now),
                    OneUseLeaf::new(other),
                    None,
                    None,
                )
                .is_err(),
                "{name} must not serve the other use"
            );
        }
    }
    for (class, listed, honest) in [
        (
            "workload",
            [[0x10, 0x02], [0x20, 0x02]].as_slice(),
            [[0x10, 0x01], [0x20, 0x01]].as_slice(),
        ),
        (
            "devices",
            [[0x30, 0x04]].as_slice(),
            [[0x30, 0x01], [0x30, 0x03]].as_slice(),
        ),
    ] {
        let der = der_b64(&v1["crls"][class]["der_b64"]);
        let crl: CertRevocationList<'_> =
            BorrowedCertRevocationList::from_der(&der).unwrap().into();
        for serial in listed {
            assert!(
                crl.find_serial(serial).unwrap().is_some(),
                "{class}: {serial:?} is on the CRL"
            );
        }
        for serial in honest {
            assert!(
                crl.find_serial(serial).unwrap().is_none(),
                "{class}: {serial:?} is not"
            );
        }
    }
}

#[test]
fn v2_is_the_exact_statement_its_payload_and_key_give() {
    let v2 = load("v2-statement.json");
    let payload = jcs(&v2["payload"]);
    assert_eq!(
        payload,
        v2["payload_jcs"].as_str().unwrap(),
        "the payload is RFC 8785"
    );
    assert_eq!(
        jcs(&v2["protected_header"]),
        format!(
            r#"{{"alg":"EdDSA","kid":{}}}"#,
            Value::String(v2["kid"].as_str().unwrap().to_owned())
        ),
        "the header is exactly {{alg, kid}}"
    );
    let header = jcs(&v2["protected_header"]);
    let input = format!("{}.{}", b64u(header.as_bytes()), b64u(payload.as_bytes()));
    let seed = hex_bytes(v2["signer_seed_hex"].as_str().unwrap());
    let key = Ed25519KeyPair::from_seed_unchecked(&seed).unwrap();
    let expected = format!("{input}.{}", b64u(key.sign(input.as_bytes()).as_ref()));
    assert_eq!(
        expected,
        v2["statement"].as_str().unwrap(),
        "Ed25519 is deterministic"
    );
    assert!(
        v2["payload"].get("exp").is_none() && v2["payload"].get("typ").is_none(),
        "no exp, no typ in the statement"
    );
}

#[test]
fn v3_hashes_p_and_the_attached_payloads_match() {
    let v3 = load("v3-envelope-ed25519.json");
    let key =
        Ed25519KeyPair::from_seed_unchecked(&hex_bytes(v3["key"]["seed_hex"].as_str().unwrap()))
            .unwrap();
    assert_eq!(
        hex(ring::signature::KeyPair::public_key(&key).as_ref()),
        v3["key"]["public_hex"].as_str().unwrap(),
        "RFC 8032 TEST 1"
    );
    for (id, v) in v3["vectors"].as_object().unwrap() {
        let props = if v["forwardedProps"].is_null() {
            Value::Object(Map::new())
        } else {
            v["forwardedProps"].clone()
        };
        assert_eq!(
            jcs(&v["content"]),
            v["content_jcs"].as_str().unwrap(),
            "{id} content JCS"
        );
        assert_eq!(
            jcs(&props),
            v["props_jcs"].as_str().unwrap(),
            "{id} props JCS"
        );
        assert_eq!(
            sha256_b64u(jcs(&v["content"]).as_bytes()),
            v["content_sha256"],
            "{id}"
        );
        assert_eq!(
            sha256_b64u(jcs(&props).as_bytes()),
            v["props_sha256"],
            "{id}"
        );
        // `p`: the SHA-256 of the RFC 8785 form of the five members only the chat request holds.
        assert_eq!(jcs(&v["p_members"]), v["p_jcs"].as_str().unwrap(), "{id}");
        assert_eq!(
            sha256_b64u(v["p_jcs"].as_str().unwrap().as_bytes()),
            v["p"],
            "{id}"
        );
        assert_eq!(
            v["p_members"]["content_sha256"], v["content_sha256"],
            "{id}"
        );
        assert_eq!(v["p_members"]["props_sha256"], v["props_sha256"], "{id}");
        let envelope = v["envelope"].as_str().unwrap();
        assert_eq!(sha256_b64u(envelope.as_bytes()), v["env_sha256"], "{id}");
        let [eh, ep, _] = envelope.split('.').collect::<Vec<_>>()[..] else {
            panic!("{id}: three parts");
        };
        let payload = canonical_segment(ep, &PERSON_MEMBERS).unwrap();
        assert_eq!(payload["p"], v["p"], "{id}: the payload carries p");
        assert_eq!(
            URL_SAFE_NO_PAD.decode(ep).unwrap(),
            v["payload_jcs"].as_str().unwrap().as_bytes(),
            "{id}: the payload is attached"
        );
        canonical_segment(eh, &["alg", "kid"]).unwrap();
        let input = format!("{eh}.{ep}");
        assert_eq!(
            format!("{input}.{}", b64u(key.sign(input.as_bytes()).as_ref())),
            envelope,
            "{id}: Ed25519 is deterministic"
        );
    }
}

#[test]
fn every_call_gets_its_expected_answer() {
    let calls = load("calls.json");
    let cfg = Config::from(&calls);
    let trust = Trust::load();
    let mut wrong = Vec::new();
    for case in calls["cases"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let ctx = Context::merged(&calls["context_defaults"], &case["context"]);
        let registry = Registry::from(&calls, &ctx.registry_patch);
        let request = Request::from(case);
        let got = verify(&cfg, &trust, &registry, &case["headers"], &request, &ctx);
        let expected = match case["expect"]["result"].as_str().unwrap() {
            "allow" => Ok(()),
            _ => Err(case["expect"]["reason"].as_str().unwrap()),
        };
        println!("{id:12} expected {expected:?}, got {got:?}");
        if got != expected {
            wrong.push(format!("{id}: expected {expected:?}, got {got:?}"));
        }
    }
    let total = calls["cases"].as_array().unwrap().len();
    assert!(
        total >= 50,
        "V2..V4, the same-run repeat, N1..N17, D1, D2, DN1..DN10, TN1..TN14, W1 and WN1 are all there ({total})"
    );
    assert!(
        wrong.is_empty(),
        "the reference verifier disagrees with the vectors:\n{}",
        wrong.join("\n")
    );
}

#[test]
fn every_negative_names_a_reason_of_the_contract_and_each_reason_is_used() {
    let reasons = [
        "missing",
        "malformed",
        "expired",
        "bad_chain",
        "revoked",
        "crl_stale",
        "not_owner",
        "bad_signature",
        "replayed",
        "mismatch",
        "unknown_key",
    ];
    let calls = load("calls.json");
    let count = |prefix: &str| {
        calls["cases"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| {
                let id = c["id"].as_str().unwrap();
                id.starts_with(prefix) && id[prefix.len()..].bytes().all(|b| b.is_ascii_digit())
            })
            .count()
    };
    assert_eq!(count("N"), 17, "N1..N17");
    assert_eq!(count("DN"), 10, "DN1..DN10");
    assert_eq!(count("TN"), 14, "TN1..TN14");
    let mut used = std::collections::BTreeSet::new();
    for case in calls["cases"].as_array().unwrap() {
        if case["expect"]["result"] == "deny" {
            let reason = case["expect"]["reason"].as_str().unwrap();
            assert!(reasons.contains(&reason), "{}: {reason}", case["id"]);
            used.insert(reason);
        }
    }
    assert_eq!(
        used.len(),
        reasons.len(),
        "every reason has a case: {used:?}"
    );
}

#[test]
fn v5_is_the_exact_device_envelope_and_v6_verifies() {
    let v3 = load("v3-envelope-ed25519.json");
    let key =
        Ed25519KeyPair::from_seed_unchecked(&hex_bytes(v3["key"]["seed_hex"].as_str().unwrap()))
            .unwrap();
    let v5 = load("v5-device-envelope-ed25519.json");
    let envelope = v5["envelope"].as_str().unwrap();
    let [eh, ep, _] = envelope.split('.').collect::<Vec<_>>()[..] else {
        panic!("V5 has three parts");
    };
    let payload = URL_SAFE_NO_PAD.decode(ep).unwrap();
    assert_eq!(
        payload,
        v5["payload_jcs"].as_str().unwrap().as_bytes(),
        "V5's payload is attached"
    );
    canonical_segment(ep, &PERSON_MEMBERS).expect("V5's payload is RFC 8785 with four members");
    let input = format!("{eh}.{ep}");
    assert_eq!(
        format!("{input}.{}", b64u(key.sign(input.as_bytes()).as_ref())),
        envelope,
        "Ed25519 is deterministic"
    );
    // V6 is ECDSA: it verifies under the registered certificate's key, its bytes are not compared.
    let calls = load("calls.json");
    let v6 = load("v6-device-envelope-es256.json");
    let envelope = v6["envelope"].as_str().unwrap();
    let [eh, ep, es] = envelope.split('.').collect::<Vec<_>>()[..] else {
        panic!("V6 has three parts");
    };
    let kid = v6["key"]["kid"].as_str().unwrap();
    let registry = Registry::from(&calls, &Value::Object(Map::new()));
    let leaf = leaf_key(registry.resolve(kid).unwrap()[0].as_ref()).unwrap();
    assert!(!leaf.ed25519, "V6's certificate holds a P-256 key");
    jws_verify(
        &leaf,
        "ES256",
        format!("{eh}.{ep}").as_bytes(),
        &URL_SAFE_NO_PAD.decode(es).unwrap(),
    )
    .expect("V6 verifies");
}

#[test]
fn v7_are_the_exact_turn_signatures_their_keys_give() {
    let calls = load("calls.json");
    let v7 = load("v7-turn-signature.json");
    for id in ["V7a", "V7b"] {
        let v = &v7["vectors"][id];
        let turn = v["turn_signature"].as_str().unwrap();
        let [h, p, _] = turn.split('.').collect::<Vec<_>>()[..] else {
            panic!("{id} has three parts");
        };
        let header = canonical_segment(h, &["alg", "kid"]).unwrap();
        assert_eq!(header["kid"], v["kid"], "{id}");
        assert_eq!(
            URL_SAFE_NO_PAD.decode(p).unwrap(),
            v["payload_jcs"].as_str().unwrap().as_bytes(),
            "{id} payload is attached"
        );
        canonical_segment(p, &["iat", "nonce"]).expect("the payload is {iat, nonce} alone");
        // The verifier's rebuild: the binding from the request, the run and the prompt headers.
        let case = calls["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == v["call"])
            .unwrap();
        let prompt_jti = match case["headers"]["Prompt-Statement"].as_str() {
            Some(statement) => {
                let payload =
                    canonical_segment(statement.split('.').nth(1).unwrap(), &STATEMENT_MEMBERS)
                        .unwrap();
                payload["jti"].as_str().unwrap().to_owned()
            }
            None => {
                let envelope = case["headers"]["Prompt-User-Signature"].as_str().unwrap();
                let payload =
                    canonical_segment(envelope.split('.').nth(1).unwrap(), &PERSON_MEMBERS)
                        .unwrap();
                payload["nonce"].as_str().unwrap().to_owned()
            }
        };
        let binding = turn_binding(&Request::from(case), "run-test-0001", &prompt_jti);
        assert_eq!(
            binding,
            v["binding_jcs"].as_str().unwrap(),
            "{id}'s binding"
        );
        let input = format!("{h}.{p}.{}", b64u(binding.as_bytes()));
        assert_eq!(input, v["signing_input"].as_str().unwrap(), "{id}");
        let key = Ed25519KeyPair::from_seed_unchecked(&hex_bytes(
            v7["keys"][id]["seed_hex"].as_str().unwrap(),
        ))
        .unwrap();
        assert_eq!(
            format!("{h}.{p}.{}", b64u(key.sign(input.as_bytes()).as_ref())),
            turn,
            "{id}: Ed25519 is deterministic"
        );
    }
}

fn hex_bytes(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn v8_the_web_envelope_verifies_under_a_certificate_of_kind_web() {
    let calls = load("calls.json");
    let cfg = Config::from(&calls);
    let v8 = load("v8-web-envelope-es256.json");
    let envelope = v8["envelope"].as_str().unwrap();
    let [eh, ep, es] = envelope.split('.').collect::<Vec<_>>()[..] else {
        panic!("V8 has three parts");
    };
    assert_eq!(
        URL_SAFE_NO_PAD.decode(eh).unwrap(),
        v8["protected_header_jcs"].as_str().unwrap().as_bytes()
    );
    canonical_segment(ep, &PERSON_MEMBERS).expect("V8's payload is RFC 8785 with four members");
    let kid = v8["key"]["kid"].as_str().unwrap();
    let registry = Registry::from(&calls, &Value::Object(Map::new()));
    let leaf_der = &registry.resolve(kid).unwrap()[0];
    let leaf = leaf_key(leaf_der.as_ref()).unwrap();
    assert!(!leaf.ed25519, "the web's certificate holds a P-256 key");
    jws_verify(
        &leaf,
        "ES256",
        format!("{eh}.{ep}").as_bytes(),
        &URL_SAFE_NO_PAD.decode(es).unwrap(),
    )
    .expect("V8 verifies");
    let cert = EndEntityCert::try_from(leaf_der).unwrap();
    let uris: Vec<&str> = cert.valid_uri_names().collect();
    assert_eq!(uris.len(), 1, "one URI SAN");
    assert_eq!(
        parse_person_san(&cfg, uris[0]),
        Some(PersonSan {
            sub: "test-person-alice".into(),
            kind: "web".into(),
            device: "dev-test-web".into()
        })
    );
    // A kind that is not one of the three, a missing member or an extra one is not a person's SAN.
    for bad in [
        "urn:another:person:test-person-alice:tablet:dev-test-web",
        "urn:another:person:test-person-alice:web",
        "urn:another:person:test-person-alice:web:dev:extra",
        "urn:another:person:test-person-alice",
        "urn:another:device:dev-test-web",
    ] {
        assert_eq!(parse_person_san(&cfg, bad), None, "{bad}");
    }
}

/// The verifier's record of a run, written by its first signed call (row 30).
struct RunRecord {
    san: PersonSan,
    last_signed_at: i64,
}

/// The continuation check of ADR-0034 (as amended), in its order. `None` is allow.
fn continuation(
    window: i64,
    record: Option<&RunRecord>,
    sub: &str,
    device: &str,
    at: i64,
    idp_allows: bool,
) -> Option<&'static str> {
    let record = record.ok_or("no_signed_start");
    let record = match record {
        Ok(r) => r,
        Err(reason) => return Some(reason),
    };
    if record.san.kind != "desktop" {
        return Some("not_desktop");
    }
    if record.san.sub != sub {
        return Some("not_owner");
    }
    if record.san.device != device {
        return Some("other_device");
    }
    if at - record.last_signed_at > window {
        return Some("window_closed");
    }
    if !idp_allows {
        return Some("not_allowed");
    }
    None
}

/// Authorino's order (row 23): any signature header, the signed path, never a fall through; then the
/// injector's token; then a bearer token; then nothing.
fn path_of(
    present: &[&str],
    signature_headers: &[&str],
    injector: bool,
    bearer: bool,
) -> &'static str {
    if present.iter().any(|h| signature_headers.contains(h)) {
        "signed"
    } else if injector {
        "injector"
    } else if bearer {
        "bearer"
    } else {
        "refused"
    }
}

#[test]
fn v9_the_path_order_the_injector_lease_and_the_continuation_check() {
    let calls = load("calls.json");
    let cfg = Config::from(&calls);
    let v9 = load("v9-paths-and-continuation.json");
    let window = v9["config"]["continuation_window_s"].as_i64().unwrap();
    let signing: Vec<&str> = v9["config"]["signing_clients"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap())
        .collect();
    assert_eq!(signing, cfg.signing_clients, "one list of signing clients");
    let signature_headers: Vec<&str> = v9["config"]["signature_headers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap())
        .collect();
    let mut wrong = Vec::new();

    for case in v9["paths"].as_array().unwrap() {
        let present: Vec<&str> = case["present"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h.as_str().unwrap())
            .collect();
        let got = path_of(
            &present,
            &signature_headers,
            case["injector_token"].as_bool().unwrap(),
            case["bearer"].as_bool().unwrap(),
        );
        if got != case["expect"].as_str().unwrap() {
            wrong.push(format!("{}: got {got}", case["id"]));
        }
    }

    for case in v9["injector"].as_array().unwrap() {
        let lease = &case["lease"];
        let got = match (
            lease["live"].as_bool().unwrap(),
            lease["signed"].as_bool().unwrap(),
        ) {
            (false, _) => Err("no_lease"),
            (true, true) => Err("signed_run"),
            (true, false) => Ok(()),
        };
        let expected = match case["expect"]["result"].as_str().unwrap() {
            "allow" => Ok(()),
            _ => Err(case["expect"]["reason"].as_str().unwrap()),
        };
        if got != expected {
            wrong.push(format!(
                "{}: expected {expected:?}, got {got:?}",
                case["id"]
            ));
        }
    }

    // The leaves the cases name: the record a signed call writes comes from the leaf's own SAN.
    let trust = Trust::load();
    let _ = trust;
    let v1 = load("v1-chain.json");
    let san_of = |leaf: &str| -> PersonSan {
        let der = der_b64(&v1["leaves"][leaf]["der_b64"]);
        let der = CertificateDer::from(der);
        let cert = EndEntityCert::try_from(&der).unwrap();
        let uris: Vec<&str> = cert.valid_uri_names().collect();
        parse_person_san(&cfg, uris[0]).expect("a person's SAN")
    };
    for case in v9["continuation"].as_array().unwrap() {
        let idp_allows = case["idp_allows"].as_bool().unwrap();
        let mut records: Vec<(String, RunRecord)> = Vec::new();
        for step in case["steps"].as_array().unwrap() {
            let run = step["run"].as_str().unwrap().to_owned();
            let at = step["at"].as_i64().unwrap();
            if step["step"] == "signed" {
                match records.iter_mut().find(|(r, _)| *r == run) {
                    Some((_, record)) => record.last_signed_at = at,
                    None => records.push((
                        run,
                        RunRecord {
                            san: san_of(step["leaf"].as_str().unwrap()),
                            last_signed_at: at,
                        },
                    )),
                }
                continue;
            }
            let token = &step["token"];
            let azp = token["azp"].as_str().unwrap();
            let record = records.iter().find(|(r, _)| *r == run).map(|(_, rec)| rec);
            // A client that does not sign never reaches the check (row 30).
            let got = if signing.contains(&azp) {
                continuation(
                    window,
                    record,
                    token["sub"].as_str().unwrap(),
                    token["device"].as_str().unwrap(),
                    at,
                    idp_allows,
                )
            } else {
                None
            };
            let expected = match step["expect"]["result"].as_str().unwrap() {
                "allow" => None,
                _ => Some(step["expect"]["reason"].as_str().unwrap()),
            };
            if got != expected {
                wrong.push(format!(
                    "{}: expected {expected:?}, got {got:?}",
                    case["id"]
                ));
            }
            // An allowed continuation is marked unsigned; a bearer of a client that does not sign is not.
            let marks = step["expect"].get("x_signed").map(|v| v.as_bool().unwrap());
            if got.is_none() && signing.contains(&azp) {
                assert_eq!(marks, Some(false), "{}: x-signed is false", case["id"]);
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "the reference disagrees with V9:\n{}",
        wrong.join("\n")
    );
    // Every refusal reason of the continuation check is used by a case, and each by one change only.
    let used: std::collections::BTreeSet<&str> = v9["continuation"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|c| c["steps"].as_array().unwrap())
        .filter_map(|s| s["expect"]["reason"].as_str())
        .collect();
    for reason in [
        "no_signed_start",
        "not_desktop",
        "not_owner",
        "other_device",
        "window_closed",
        "not_allowed",
    ] {
        assert!(used.contains(reason), "no case for {reason}");
    }
}

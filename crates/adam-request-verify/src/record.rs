//! The sealed certificate record of ADR-0034 B9. The identity provider validates the chain once, when it issues the certificate, and
//! seals the result into Redis under `cert:<kid>`. The seal is the identity provider's Ed25519 signature over
//! `"cert-cache/1" || kid || record`, so a writer of Redis cannot add a key the edge accepts and a record cannot move to
//! another `kid`. The edge builds no chain.

use ciborium::Value;

use crate::cbor::{as_int, strict};
use crate::cose::Key;
use crate::error::Reason;

const SEAL_DOMAIN: &[u8] = b"cert-cache/1";

/// What a record says. The purpose is the number of ADR-0034 B3's uses: 1 prompt, 2 turn, 3 request, 4 statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyRecord {
    /// The key.
    pub key: Key,
    /// The person (or workload) the key belongs to.
    pub sub: String,
    /// The device (or run).
    pub device: String,
    /// `phone`, `desktop`, `web`, `agent`, or empty.
    pub kind: String,
    /// 1 prompt, 2 turn, 3 request, 4 statement.
    pub purpose: i64,
    /// 1 workload, 2 devices.
    pub issuer_class: i64,
    /// Valid from, seconds.
    pub not_before: i64,
    /// Valid to, seconds.
    pub not_after: i64,
}

/// A prompt key's purpose.
pub const PURPOSE_PROMPT: i64 = 1;
/// A request key's purpose.
pub const PURPOSE_REQUEST: i64 = 3;
/// The issuer class of a person's (or webhook's) device keys.
pub const ISSUER_DEVICES: i64 = 2;

/// Check the seal of `sealed` (`[record, seal]`, deterministic CBOR) for `kid` under the identity provider's key, and read the
/// record.
///
/// # Errors
/// [`Reason::UnknownKey`] for a seal that does not verify or a record that is not the one ADR-0034 B9 describes.
pub fn open(kid: &[u8], sealed: &[u8], idp: &Key) -> Result<KeyRecord, Reason> {
    let Some(Value::Array(a)) = strict(sealed) else {
        return Err(Reason::UnknownKey);
    };
    let [Value::Bytes(body), Value::Bytes(sig)] = &a[..] else {
        return Err(Reason::UnknownKey);
    };
    idp.verify_raw(&[SEAL_DOMAIN, kid, body].concat(), sig)
        .map_err(|_| Reason::UnknownKey)?;
    let Some(Value::Array(rec)) = strict(body) else {
        return Err(Reason::UnknownKey);
    };
    let [
        Value::Bool(ed25519),
        Value::Bytes(public),
        Value::Text(sub),
        Value::Text(device),
        Value::Text(kind),
        purpose,
        issuer_class,
        not_before,
        not_after,
    ] = &rec[..]
    else {
        return Err(Reason::UnknownKey);
    };
    let (Some(purpose), Some(issuer_class), Some(not_before), Some(not_after)) = (
        as_int(purpose),
        as_int(issuer_class),
        as_int(not_before),
        as_int(not_after),
    ) else {
        return Err(Reason::UnknownKey);
    };
    Ok(KeyRecord {
        key: Key {
            ed25519: *ed25519,
            public: public.clone(),
        },
        sub: sub.clone(),
        device: device.clone(),
        kind: kind.clone(),
        purpose,
        issuer_class,
        not_before,
        not_after,
    })
}

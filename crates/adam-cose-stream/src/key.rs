//! A public key as the profile uses it, and the two byte strings every signature covers.

use ring::digest::{SHA256, digest};
use ring::signature::{ECDSA_P256_SHA256_FIXED, ED25519, UnparsedPublicKey, VerificationAlgorithm};

use crate::cbor::{bytes, encode, text};
use crate::error::Error;
use ciborium::Value;

/// SHA-256.
#[must_use]
pub fn sha256(b: &[u8]) -> Vec<u8> {
    digest(&SHA256, b).as_ref().to_vec()
}

/// A public key as a sealed record holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Key {
    /// Ed25519 (`-19`), else ECDSA P-256 (`-9`) with an uncompressed point.
    pub ed25519: bool,
    /// The raw public key.
    pub public: Vec<u8>,
}

impl Key {
    /// The COSE algorithm the verifier puts into the signed bytes. It comes from the key and never from the message.
    #[must_use]
    pub const fn alg(&self) -> i64 {
        if self.ed25519 { -19 } else { -9 }
    }

    /// A raw signature over `msg`.
    ///
    /// # Errors
    /// [`Error::BadSignature`].
    pub fn verify_raw(&self, msg: &[u8], sig: &[u8]) -> Result<(), Error> {
        let alg: &dyn VerificationAlgorithm = if self.ed25519 {
            &ED25519
        } else {
            &ECDSA_P256_SHA256_FIXED
        };
        UnparsedPublicKey::new(alg, &self.public)
            .verify(msg, sig)
            .map_err(|_| Error::BadSignature)
    }
}

/// The `Sig_structure` of RFC 9052: `["Signature1", protected, external_aad, payload]`.
#[must_use]
pub fn to_be_signed(prot: &[u8], external_aad: &[u8], payload: &[u8]) -> Vec<u8> {
    encode(&Value::Array(vec![
        text("Signature1"),
        bytes(prot),
        bytes(external_aad),
        bytes(payload),
    ]))
    .unwrap_or_default()
}

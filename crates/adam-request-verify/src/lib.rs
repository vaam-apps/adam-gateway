//! adam-request-verify: the check of a signed request (ADR-0068), shared by the edge and the model gateway. A request is
//! signed with a `Request-Signature` (a detached `COSE_Sign1`, the credential of a call with no body) or with a signed body in
//! `application/vnd.another.cose+cbor-seq; v=1`: a single message for a small body, a stream (`Stream-Header`) for a larger
//! one. The key's record is the one the identity provider sealed into Redis under `<prefix>cert:{<kid>}`; this crate opens the
//! seal, checks the signature for one audience, and claims the nonce, in the order and with the limits the edge has always
//! used.
//!
//! The modules, from the inside out:
//!
//! | Module | What |
//! |---|---|
//! | [`cbor`], [`cose`], [`record`], [`stream`] | the wire of ADR-0033 and ADR-0034: deterministic CBOR, `COSE_Sign1`, the sealed record, the signed body |
//! | [`error`] | the closed set of refusal reasons |
//! | [`ports`], [`testkit`] | the boundaries (`CredentialStore`, `ReplayStore`, `RateStore`, `Clock`) and their fakes |
//! | [`redis_store`] | the Redis adapter of the three stores |
//! | [`shed`] | the short in-process memory of refusals Redis gave: unknown key ids, keys and addresses over a limit |
//! | [`record_cache`] | the short in-process memory of certificate records, by key id: a hit saves a Redis round trip |
//! | [`verify`] | the decision on a signature, a signed body (a stream or a single message) and a WebSocket ticket |
//! | [`sign`] | the signing side, for tests, tools and the load generator |
//!
//! What a caller does with the decision (stamp headers, proxy, answer a WebSocket) is the caller's: the edge's
//! `proxy` and `ws`, the gateway's `signed_agents`.

pub use adam_cose_stream::cbor;
pub mod cose;
pub mod error;
pub mod ports;
pub mod record;
pub mod record_cache;
pub mod redis_store;
pub mod shed;
pub mod sign;
pub mod stream;
pub mod testkit;
pub mod verify;

//! What the Another services share, so each service is its own logic and a `main` and nothing else:
//!
//! - [`config`]: env configuration, read through an injectable lookup so it is testable without
//!   `std::env::set_var`; and [`config::file`], the YAML loader that replaces it (ADR-0050).
//! - [`telemetry`]: `tracing` plus an optional OTLP exporter and W3C trace-context extraction.
//! - [`metrics`]: the OTLP metrics side of the same switch; off without an endpoint.
//! - [`base_path`]: `listen.basePath`, the path a service's business routes are served under.
//! - [`catalog`]: `/.well-known/api-catalog` (RFC 9727), built from a `catalog:` block of the file (ADR-0070).
//! - [`auth`]: the doors, which **fail closed**: the edge's stamp ([`auth::edge`]) and `JwksVerifier`, which
//!   verifies a bearer JWT against a JWKS. A missing or bad credential and an unreachable JWKS end in a
//!   refusal, never in an anonymous or default principal.
//! - [`edge_store`]: the key prefix the edge and the identity service share in the edge's Redis.
//! - [`serve`]: serves a router until SIGTERM/SIGINT, then drains in-flight requests.

pub mod auth;
pub mod base_path;
pub mod catalog;
pub mod config;
pub mod edge_store;
pub mod metrics;
pub mod serve;
pub mod telemetry;

#[cfg(feature = "testing")]
pub mod testing;

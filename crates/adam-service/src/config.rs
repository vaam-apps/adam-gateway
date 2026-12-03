//! Configuration: the bearer-token verifier's settings, the YAML loader a service reads its file with
//! ([`file`]) and what a service's `main` does with it ([`startup`]), all of ADR-0053.
//!
//! A service reads **one YAML file** and no `{PREFIX}_*` variable. The only variables read, besides the
//! ones a `{ env: NAME }` secret reference names, are the platform's `HOST` and `PORT`
//! ([`listen_addr`]).
//!
//! Nothing here has a permissive default: a missing JWKS URL, issuer or audience is a startup
//! error, so a mis-wired deployment crashes instead of verifying nothing.

use std::net::SocketAddr;
use std::time::Duration;

pub mod file;
pub mod startup;

/// A configuration variable is missing or malformed.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("{0} is required")]
    Missing(String),
    #[error("{name} is invalid: {reason}")]
    Invalid { name: String, reason: String },
}

/// How a service authenticates callers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthConfig {
    /// Where the issuer publishes its signing keys (another-idp's `jwks_uri`).
    pub jwks_url: String,
    /// The `iss` every accepted token must carry.
    pub issuer: String,
    /// The `aud` every accepted token must name. A person's token names the BFF, the services
    /// behind it and the gateway at once (ADR-0007), so each service checks for itself.
    pub audience: String,
    /// How long a fetched key set is trusted before it is fetched again. The set is refreshed in
    /// the background at half this interval, so a request rarely waits for the issuer; past this,
    /// an unreachable JWKS refuses every token once the grace that follows has also run out
    /// ([`Self::jwks_grace`]).
    pub jwks_ttl: Duration,
    /// The shortest gap between two fetches caused by an unknown `kid`, so a stream of forged
    /// key ids cannot turn this service into a JWKS-fetch amplifier.
    pub jwks_min_refetch: Duration,
    /// Per-request timeout for the JWKS fetch.
    pub jwks_timeout: Duration,
    /// Accept a DPoP-bound access token that arrives with no DPoP proof.
    ///
    /// Design decision 14: the Another App BFF verifies the proof and forwards the person's token
    /// as is, and a NetworkPolicy makes the BFF the only workload that can reach these services
    /// with such a token. **This flag is that trust boundary written down**: leave it `false`
    /// (the default) anywhere the NetworkPolicy is not in force and every bound token is refused.
    pub trust_proofless_bound_tokens: bool,
}

impl AuthConfig {
    /// How long a key set may still be used once its TTL has run out, while the refresh keeps
    /// failing.
    ///
    /// Half the TTL, capped at a minute. The key set is refreshed in the background at half its
    /// TTL (ANR-1666), so the grace is only ever reached when the issuer is unreachable; it turns
    /// a JWKS outage of a few seconds into requests that keep being served instead of a `503`
    /// storm. It stays bounded: a key the issuer has retired stops being honoured within a minute
    /// of the TTL it was already trusted for.
    pub fn jwks_grace(&self) -> Duration {
        (self.jwks_ttl / 2).min(Duration::from_secs(60))
    }
}

/// The address a service listens on, with the platform's `HOST`/`PORT` taking precedence.
///
/// A deployment may randomise the listen address, so the platform's variables win over whatever the
/// service configured for itself (ANR-1558, ANR-1580). The order is:
///
/// 1. `PORT`, then the port the service's file configured (`listen`);
/// 2. `HOST`, then the host it configured, then `0.0.0.0`.
///
/// An empty variable counts as unset — a chart that renders `HOST=""` must not stop the service.
/// A `HOST` that is set and unparseable is an error naming `HOST`, never a silent fallback to
/// `0.0.0.0`: binding somewhere other than where the platform asked is worse than not starting.
pub fn listen_addr(configured: SocketAddr) -> Result<SocketAddr, ConfigError> {
    listen_addr_from(configured, |name| std::env::var(name).ok())
}

/// [`listen_addr`] through an injectable lookup, so a test needs no `std::env::set_var`.
pub fn listen_addr_from(
    configured: SocketAddr,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<SocketAddr, ConfigError> {
    let value = |name: &str| {
        lookup(name)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let port = match value("PORT") {
        None => configured.port(),
        Some(raw) => raw
            .parse::<u16>()
            .ok()
            .filter(|port| *port > 0)
            .ok_or_else(|| ConfigError::Invalid {
                name: "PORT".to_owned(),
                reason: "expected a whole number between 1 and 65535".to_owned(),
            })?,
    };
    let host = match value("HOST") {
        None => configured.ip(),
        Some(raw) => raw
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .map_err(|_| ConfigError::Invalid {
                name: "HOST".to_owned(),
                reason: "expected an IP address (a name would need a resolver at startup)"
                    .to_owned(),
            })?,
    };
    Ok(SocketAddr::new(host, port))
}

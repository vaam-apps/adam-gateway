//! Authentication for the Another services.
//!
//! A service behind the edge reads the person from the edge's stamp ([`edge`]) and checks no credential of theirs
//! (ADR-0075, ADR-0077). It also takes a service's service stamp ([`edge::service_headers`]) for the calls
//! services make inside the cluster, and no token at all.
//!
//! [`JwksVerifier`] verifies a bearer JWT against a cached JWKS and yields a [`Principal`].
//!
//! # It fails closed
//!
//! Every path that does not end in a verified token ends in an error, which a service renders
//! as a 4xx/5xx before any handler runs. There is no anonymous principal, no default `kind`, and no cached "allow":
//!
//! | situation                                        | result                     |
//! |--------------------------------------------------|----------------------------|
//! | no `Authorization`, other scheme, empty token    | 401                        |
//! | malformed JWT, `alg` outside the allow-list      | 401                        |
//! | bad signature / `iss` / `aud` / `exp` / `nbf`    | 401                        |
//! | no `sub`, or an empty one                        | 401                        |
//! | `kid` the issuer does not publish                | 401                        |
//! | JWKS unreachable, past the TTL and its grace     | 503 (refused, not allowed) |
//! | DPoP-bound token, no proof, boundary not trusted | 401                        |
//! | a DPoP proof is presented                        | 401 (not verifiable here)  |
//!
//! # DPoP, and who the OP is
//!
//! The identity provider embeds Authkestra as the OpenID Provider (ADR-0009), but nothing here
//! depends on that: this module verifies the *access token* an OP issued, against that OP's JWKS,
//! whoever the OP is. Two details are deliberately explicit:
//!
//! 1. [`DpopPolicy`], decided from the token's `cnf.jkt` (RFC 9449 §6). DPoP is enabled
//!    (ADR-0023, which superseded ADR-0008): a person's access token is DPoP-bound, the Another App BFF verifies the proof and forwards the token
//!    (ADR-0007), and these services accept it without a proof only when the deployment says the
//!    network boundary guarantees the caller is the BFF
//!    ([`AuthConfig::trust_proofless_bound_tokens`](crate::config::AuthConfig)). Verifying a proof
//!    here, for a caller that is not the BFF, is not written: a proof is refused, not skipped.
//! 2. [`Principal::from_subject`]: `sub` starting `svc:` is a service principal (a
//!    client id, e.g. `svc:staff`, in another-staff's own door), anything else is a person whose `sub`
//!    is their user id, which is also their personal account id.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use jsonwebtoken::{
    Algorithm, DecodingKey, Validation, decode, decode_header,
    jwk::{Jwk, JwkSet},
};
use serde::Deserialize;
use tokio::sync::{Mutex, RwLock};

use crate::config::AuthConfig;

/// The signature algorithms accepted. Asymmetric only: a symmetric (`HS*`) or `none` token can
/// never be verified against a published key set, and allowing one invites key confusion.
pub const ALLOWED_ALGORITHMS: [Algorithm; 4] = [
    Algorithm::RS256,
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::EdDSA,
];

/// Why a request was refused. Never carries token contents.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AuthError {
    #[error("authentication is required")]
    Missing,
    #[error("the credential is malformed")]
    Malformed,
    #[error("the token's algorithm is not accepted")]
    UnsupportedAlgorithm,
    #[error("the token's signing key is unknown")]
    UnknownKey,
    #[error("the token is not valid")]
    Invalid,
    #[error("the token is bound to a device key and carries no proof")]
    ProofRequired,
    #[error("DPoP proofs are not verified by this service")]
    ProofUnsupported,
    #[error("the issuer's signing keys cannot be reached")]
    KeysUnavailable,
}

/// Whose token it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrincipalKind {
    /// A person: `id` is their user id, which is also their personal account id.
    User,
    /// A service acting as itself: `id` is its client id, `svc:...`.
    Service,
}

impl PrincipalKind {
    /// The value the schemas compare `auth().kind` against.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Service => "service",
        }
    }
}

/// The verified caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Principal {
    pub id: String,
    pub kind: PrincipalKind,
    /// The OAuth client the token was issued to: its `client_id` claim (RFC 9068), else `azp`.
    /// Which app a person signed in with (web, desktop); `None` when the token names none.
    /// It picks where a person is sent back to, and the device kind the identity provider writes into a
    /// device certificate (ADR-0038). It grants no access by itself.
    pub client_id: Option<String>,
    /// When the person last proved who they are: the token's `auth_time` (OIDC Core 2), in
    /// seconds since the epoch. A refreshed token keeps the sign-in's. `None` when the token has
    /// none, or one that is not a whole number. The identity provider asks for a recent one before it issues
    /// a device's first certificate (ADR-0038).
    pub auth_time: Option<i64>,
    /// The token's `roles` claim: an array of strings. Absent, not an array, or an array with
    /// anything but strings in it is empty, never a guess, so a malformed claim can only remove
    /// access. Authorization inputs for services that name roles in their schema
    /// (`hasRole("support")`); the services that do not never read them.
    pub roles: Vec<String>,
    /// Whether the token is bound to a DPoP key (`cnf.jkt`, RFC 9449). Such a token reached this
    /// service without a proof only because the deployment trusts its network boundary
    /// ([`DpopPolicy::TrustNetworkBoundary`]); a procedure reachable from outside that boundary
    /// refuses it, since nobody checked the proof.
    pub dpop_bound: bool,
}

impl Principal {
    /// How a token's `sub` becomes a principal. See the module docs.
    ///
    /// The `svc:` prefix is the whole distinction, so the OP must never mint a person's `sub`
    /// that starts with it; person ids are CUID2s minted by the identity provider, never user input.
    pub fn from_subject(subject: &str) -> Result<Self, AuthError> {
        if subject.trim().is_empty() {
            return Err(AuthError::Invalid);
        }
        let kind = if subject.starts_with("svc:") {
            PrincipalKind::Service
        } else {
            PrincipalKind::User
        };
        Ok(Self {
            id: subject.to_owned(),
            kind,
            client_id: None,
            roles: Vec::new(),
            auth_time: None,
            dpop_bound: false,
        })
    }
}

/// What the deployment says about a token that is bound to a device key but arrives with no proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DpopPolicy {
    /// Refuse it. The default.
    Refuse,
    /// Accept it: the network boundary guarantees the caller is the BFF, which checked the proof.
    TrustNetworkBoundary,
}

#[derive(Debug, Deserialize)]
struct Cnf {
    jkt: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Claims {
    sub: Option<String>,
    cnf: Option<Cnf>,
    client_id: Option<String>,
    azp: Option<String>,
    roles: Option<serde_json::Value>,
    auth_time: Option<serde_json::Value>,
}

/// The strings of a `roles` claim; empty unless it is an array of nothing but non-blank strings.
fn roles_from_claim(claim: Option<serde_json::Value>) -> Vec<String> {
    let Some(serde_json::Value::Array(items)) = claim else {
        return Vec::new();
    };
    let mut roles = Vec::with_capacity(items.len());
    for item in items {
        match item {
            serde_json::Value::String(role) if !role.trim().is_empty() => roles.push(role),
            _ => return Vec::new(),
        }
    }
    roles
}

struct KeySet {
    keys: HashMap<String, Arc<DecodingKey>>,
    fetched_at: Option<Instant>,
    last_attempt: Option<Instant>,
    /// Bumped by every completed refresh attempt, successful or not. A request that queued
    /// behind another's refresh sees it moved and uses that result instead of fetching again.
    generation: u64,
}

impl KeySet {
    /// Whether the set is within its TTL and needs no refresh.
    fn is_fresh(&self, ttl: Duration) -> bool {
        self.fetched_at.is_some_and(|at| at.elapsed() < ttl)
    }

    /// Whether a key may still be served: within the TTL, or within the grace that follows it
    /// while the refresh keeps failing ([`AuthConfig::jwks_grace`]).
    fn is_usable(&self, ttl: Duration, grace: Duration) -> bool {
        self.fetched_at.is_some_and(|at| at.elapsed() < ttl + grace)
    }
}

/// The state a request and the background refresh share.
struct Shared {
    keys: RwLock<KeySet>,
    /// Held by the one task refreshing the key set.
    refresh: Mutex<()>,
}

/// Verifies JWTs against a cached, periodically refreshed JWKS.
///
/// The set is fetched at the first token and then refreshed in the background at half its TTL, so
/// a request almost never waits for the issuer. When the refresh fails, the keys keep being served
/// for a grace of half the TTL (at most a minute) and the service answers `503` only after that.
pub struct JwksVerifier {
    config: AuthConfig,
    http: reqwest::Client,
    shared: Arc<Shared>,
}

impl JwksVerifier {
    /// Builds the HTTP client; fetches nothing until the first token. The background refresh
    /// starts here when a runtime is already running.
    pub fn new(config: AuthConfig) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .timeout(config.jwks_timeout)
            .build()?;
        let verifier = Self {
            config,
            http,
            shared: Arc::new(Shared {
                keys: RwLock::new(KeySet {
                    keys: HashMap::new(),
                    fetched_at: None,
                    last_attempt: None,
                    generation: 0,
                }),
                refresh: Mutex::new(()),
            }),
        };
        verifier.spawn_refresh();
        Ok(verifier)
    }

    /// Refresh the key set at half its TTL, for as long as this verifier lives.
    ///
    /// The task holds the shared state weakly, so it ends with the verifier instead of keeping it
    /// alive. Without a running runtime (a synchronous caller) nothing is spawned and the request
    /// path refreshes on demand, exactly as before.
    fn spawn_refresh(&self) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let weak = Arc::downgrade(&self.shared);
        let config = self.config.clone();
        let http = self.http.clone();
        // Half the TTL, floored so a test's millisecond TTL cannot spin.
        let interval = (config.jwks_ttl / 2).max(Duration::from_millis(10));
        handle.spawn(async move {
            // When this task last tried. A failed refresh leaves `fetched_at` old, so the wait is
            // measured from the later of the two: otherwise a down issuer would be retried in a
            // spin instead of once per interval.
            let mut attempted: Option<Instant> = None;
            loop {
                let Some(shared) = weak.upgrade() else {
                    return;
                };
                // Sleep until the set is due. Measured, not ticked: a timer that fires a hair
                // early then costs a short re-sleep, not a whole interval of serving a set that
                // has already gone stale.
                let remaining = {
                    let set = shared.keys.read().await;
                    let since = match (set.fetched_at, attempted) {
                        (Some(fetched), Some(tried)) => Some(fetched.max(tried)),
                        (fetched, tried) => fetched.or(tried),
                    };
                    since.map_or(interval, |at| interval.saturating_sub(at.elapsed()))
                };
                tokio::time::sleep(remaining.max(Duration::from_millis(1))).await;
                let Some(shared) = weak.upgrade() else {
                    return;
                };
                let seen = {
                    let set = shared.keys.read().await;
                    // A request refreshed while this task slept: its set is not due yet.
                    if set.is_fresh(interval) {
                        continue;
                    }
                    set.generation
                };
                attempted = Some(Instant::now());
                if let Err(error) = refresh_keys(&config, &http, &shared, seen).await {
                    tracing::debug!(%error, "the background JWKS refresh failed");
                }
            }
        });
    }

    /// Fetch the key set now. Startup calls this once so a wrong URL is a log line at boot, not
    /// the first user's 503; a failure is not fatal because the JWKS may come up after us.
    pub async fn prefetch(&self) -> Result<usize, AuthError> {
        let seen = self.shared.keys.read().await.generation;
        refresh_keys(&self.config, &self.http, &self.shared, seen).await?;
        Ok(self.shared.keys.read().await.keys.len())
    }

    /// Verify `token` and return its claims, whatever shape the caller expects. The algorithm
    /// must be one of `allowed_algorithms`; the signature must verify against the cached JWKS;
    /// `iss` and `aud` must match this verifier's configuration, `exp` (30 s leeway) and `nbf`
    /// must hold, and `exp`, `iss`, `aud` and `sub` must be present. Every other claim rule is
    /// the caller's.
    pub async fn verify_claims<T>(
        &self,
        token: &str,
        allowed_algorithms: &[Algorithm],
    ) -> Result<T, AuthError>
    where
        T: serde::de::DeserializeOwned,
    {
        let header = decode_header(token).map_err(|_| AuthError::Malformed)?;
        if !allowed_algorithms.contains(&header.alg) {
            return Err(AuthError::UnsupportedAlgorithm);
        }
        let kid = header.kid.ok_or(AuthError::Malformed)?;
        let key = self.key_for(&kid).await?;

        let mut validation = Validation::new(header.alg);
        validation.set_issuer(&[self.config.issuer.as_str()]);
        validation.set_audience(&[self.config.audience.as_str()]);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        validation.validate_nbf = true;
        validation.leeway = 30;

        Ok(decode::<T>(token, &key, &validation)
            .map_err(|_| AuthError::Invalid)?
            .claims)
    }

    /// Verify `token` and return the claims that matter. `proof_presented` says whether the
    /// request carried a `DPoP` header.
    pub async fn verify(
        &self,
        token: &str,
        proof_presented: bool,
        policy: DpopPolicy,
    ) -> Result<Principal, AuthError> {
        let claims: Claims = self.verify_claims(token, &ALLOWED_ALGORITHMS).await?;

        let bound = claims.cnf.and_then(|cnf| cnf.jkt).is_some();
        if proof_presented {
            return Err(AuthError::ProofUnsupported);
        }
        if bound && policy == DpopPolicy::Refuse {
            return Err(AuthError::ProofRequired);
        }
        let mut principal = Principal::from_subject(claims.sub.as_deref().unwrap_or_default())?;
        principal.dpop_bound = bound;
        principal.client_id = claims
            .client_id
            .or(claims.azp)
            .filter(|id| !id.trim().is_empty());
        // A service token has no person, no roles and no sign-in.
        if principal.kind == PrincipalKind::User {
            principal.roles = roles_from_claim(claims.roles);
            principal.auth_time = claims
                .auth_time
                .as_ref()
                .and_then(serde_json::Value::as_i64);
        }
        Ok(principal)
    }

    async fn key_for(&self, kid: &str) -> Result<Arc<DecodingKey>, AuthError> {
        let grace = self.config.jwks_grace();
        let seen = {
            let set = self.shared.keys.read().await;
            let fresh = set.is_fresh(self.config.jwks_ttl);
            // Within the TTL, or within the grace that follows it, a cached key is served
            // without waiting for the issuer.
            if set.is_usable(self.config.jwks_ttl, grace)
                && let Some(key) = set.keys.get(kid)
            {
                return Ok(Arc::clone(key));
            }
            // A fresh set that lacks this kid is either a rotation or a forged kid. One refetch
            // per `jwks_min_refetch` serves the first without arming the second.
            let may_refetch = set
                .last_attempt
                .is_none_or(|at| at.elapsed() >= self.config.jwks_min_refetch);
            if fresh && !may_refetch {
                return Err(AuthError::UnknownKey);
            }
            set.generation
        };

        refresh_keys(&self.config, &self.http, &self.shared, seen).await?;

        let set = self.shared.keys.read().await;
        set.keys
            .get(kid)
            .map(Arc::clone)
            .ok_or(AuthError::UnknownKey)
    }
}

/// Fetch the key set once, unless another task already did since `seen_generation`.
///
/// The caller that holds `shared.refresh` does the work; the ones that queued behind it take its
/// outcome. A failure past the TTL and its grace clears the cache: verifying against a set the
/// issuer may have rotated away is worse than refusing.
async fn refresh_keys(
    config: &AuthConfig,
    http: &reqwest::Client,
    shared: &Shared,
    seen_generation: u64,
) -> Result<(), AuthError> {
    let _single_flight = shared.refresh.lock().await;
    let grace = config.jwks_grace();
    {
        // Another request refreshed while this one waited for the lock: take its outcome.
        let set = shared.keys.read().await;
        if set.generation != seen_generation {
            return if set.is_usable(config.jwks_ttl, grace) {
                Ok(())
            } else {
                Err(AuthError::KeysUnavailable)
            };
        }
    }
    let outcome = fetch(config, http).await;
    let mut set = shared.keys.write().await;
    set.generation += 1;
    set.last_attempt = Some(Instant::now());
    match outcome {
        Ok(keys) => {
            set.keys = keys;
            set.fetched_at = Some(Instant::now());
            Ok(())
        }
        Err(error) => {
            tracing::warn!(%error, "fetching the JWKS failed");
            // Past the TTL and the grace that follows it the cached keys are no longer trusted:
            // refuse rather than verify against a set the issuer may have rotated away.
            if !set.is_usable(config.jwks_ttl, grace) {
                set.keys.clear();
                set.fetched_at = None;
            }
            Err(AuthError::KeysUnavailable)
        }
    }
}

async fn fetch(
    config: &AuthConfig,
    http: &reqwest::Client,
) -> Result<HashMap<String, Arc<DecodingKey>>, String> {
    let response = http
        .get(&config.jwks_url)
        .send()
        .await
        .map_err(|error| error.to_string())?
        .error_for_status()
        .map_err(|error| error.to_string())?;
    let set: JwkSet = response.json().await.map_err(|error| error.to_string())?;
    let mut keys = HashMap::new();
    for jwk in &set.keys {
        if let Some((kid, key)) = decoding_key(jwk) {
            keys.insert(kid, Arc::new(key));
        }
    }
    if keys.is_empty() {
        return Err("the JWKS holds no usable signing key".to_owned());
    }
    Ok(keys)
}

fn decoding_key(jwk: &Jwk) -> Option<(String, DecodingKey)> {
    let kid = jwk.common.key_id.clone()?;
    if jwk
        .common
        .public_key_use
        .as_ref()
        .is_some_and(|usage| !matches!(usage, jsonwebtoken::jwk::PublicKeyUse::Signature))
    {
        return None;
    }
    DecodingKey::from_jwk(jwk).ok().map(|key| (kid, key))
}

/// `Authorization: Bearer <token>` (or `DPoP <token>`, the scheme a bound token travels under).
pub fn bearer_token(headers: &axum::http::HeaderMap) -> Result<&str, AuthError> {
    let value = headers
        .get(axum::http::header::AUTHORIZATION)
        .ok_or(AuthError::Missing)?
        .to_str()
        .map_err(|_| AuthError::Malformed)?;
    let (scheme, token) = value.split_once(' ').ok_or(AuthError::Malformed)?;
    if !(scheme.eq_ignore_ascii_case("bearer") || scheme.eq_ignore_ascii_case("dpop")) {
        return Err(AuthError::Malformed);
    }
    let token = token.trim();
    if token.is_empty() {
        return Err(AuthError::Missing);
    }
    Ok(token)
}

pub mod edge;

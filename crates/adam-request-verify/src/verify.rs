//! The decision: is this request signed by a key the identity provider vouches for, for this request and no other?
//!
//! Two credentials, one rule. A request is signed either with `Request-Signature` (use 4: a detached `COSE_Sign1` over
//! `[audience, method, path, query, SHA-256 of the body]`, so the body is read before the answer; the call a body does not
//! follow keeps it) or with a signed body in `application/vnd.another.cose+cbor-seq; v=1`, which is the only body wire. It has
//! two forms, told apart by the first item. A **stream** (`Stream-Header`, the base64url of item 0, the signed
//! configuration, and item 1, the header) is decided on the headers, and the chunks are verified as the body flows. A **single
//! message**, one `COSE_Sign1` with the body attached, has no header of its own: the media type says it is one, the whole
//! body (at most [`MAX_MESSAGE_WIRE`] bytes) is read, and the decision follows. Any other `Content-Type` of the family, an
//! unknown `v` or the type of the wire before it, is [`Reason::UnsupportedMediaType`] (415): nothing of the old wire is read.
//!
//! The order is cheap before dear: size, strict decode, the time window, then Redis for the sealed record and the denylist
//! (one round trip), then the signature, and only then the replay claim, so a forged request never writes to Redis. The claim
//! lives as long as the credential could be replayed.
//!
//! Three limits sit in that order without a round trip of their own (ADR-0068, amended 2026-11-30). A **negative cache** keeps
//! an unknown key id out of Redis for a few seconds, and concurrent lookups of one key id share one call. A **per-address**
//! count is made while the record is being fetched, so the wait is the longer of the two, not the sum. A **per-key** count rides
//! in the replay claim's pipeline, after the signature has passed, so only a request the key really signed counts against it
//! and nobody can spend another's allowance by naming their `kid`.
//!
//! A WebSocket ticket's claim also takes the connection's seat (ADR-0068, amended 2026-12-02): at most
//! `limits.keyConnections` open connections per key and `limits.accountConnections` per person, counted in Redis in the same
//! atomic round trip, so the caps mean the same at any number of replicas.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use crate::cbor::{as_int, strict};
use crate::cose::{
    self, Key, Msg, USE_REQUEST, USE_WS_TICKET, connection_id, request_context, sha256,
    ticket_context,
};
use crate::error::{Reason, Rule, StoreError};
use crate::ports::{
    Caps, Clock, CredentialStore, KeyHit, Lease, Lookup, RateStore, ReplayStore, Seat, TicketClaim,
    Window, address_bucket,
};
use crate::record::{ISSUER_DEVICES, KeyRecord, PURPOSE_PROMPT, PURPOSE_REQUEST, open};
use crate::record_cache::RecordCache;
use crate::shed::Shed;
use crate::stream::{Expect, Form, Incoming, MAX_HEADER_B64, MediaType, StreamBody, Verified};
use tokio::sync::{Mutex, OnceCell};

/// The longest `Request-Signature` the edge decodes (base64url characters). A signature is about 207.
pub const MAX_SIGNATURE_B64: usize = 1024;
/// The longest WebSocket ticket the edge decodes (base64url characters). A ticket is about 150.
pub const MAX_TICKET_B64: usize = 1024;
/// The longest single message the verifier reads whole, in bytes: a body of at most 4096 bytes and the signed header around
/// it. A larger body is a stream.
pub const MAX_MESSAGE_WIRE: u64 = 8192;
/// The first part of the media type of the signed body wire. Everything that starts so is a signed body (or a refused one):
/// an unknown `v`, another parameter and the type of the wire before it answer [`Reason::UnsupportedMediaType`], never
/// [`Reason::Missing`].
const MEDIA_FAMILY: &str = "application/vnd.another.cose";
const REPLAY_MARGIN_SECS: i64 = 5;

/// Whether a `Content-Type` is of the signed body wire's family, with or without the right `v`. A request of this family with
/// no `Stream-Header` is a single message.
#[must_use]
pub fn is_signed_body(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|ct| {
        let base = ct.split(';').next().unwrap_or("").trim();
        base.len() >= MEDIA_FAMILY.len()
            && base.is_char_boundary(MEDIA_FAMILY.len())
            && base[..MEDIA_FAMILY.len()].eq_ignore_ascii_case(MEDIA_FAMILY)
    })
}

/// The time and size limits.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// A request signature's age, seconds.
    pub iat_past: i64,
    /// How far in the future its `iat` may be, seconds.
    pub iat_future: i64,
    /// The furthest `exp` a stream header may name, seconds from now.
    pub max_stream_lifetime: i64,
    /// The furthest `exp` a WebSocket ticket may name, seconds from now. It is also the longest a connection lasts
    /// (ADR-0068, amended 2026-12-02).
    pub ws_ticket_max_lifetime: i64,
    /// The length of a rate window, seconds.
    pub rate_window_secs: u64,
    /// The most requests one key may make in a window.
    pub key_requests: u64,
    /// The most requests one address (an IPv6 one counted as its /64) may make in a window.
    pub address_requests: u64,
    /// How long an unknown key id is refused without asking Redis again, seconds.
    pub unknown_key_secs: i64,
    /// The most entries each in-process refusal set holds.
    pub shed_entries: usize,
    /// The most certificate records the edge keeps (0: none). See [`crate::record_cache`].
    pub record_cache_entries: usize,
    /// How long a record is kept, seconds.
    pub record_cache_secs: i64,
    /// The most open WebSocket connections of one key (`limits.keyConnections`).
    pub key_connections: u64,
    /// The most open WebSocket connections of one person, over all their keys (`limits.accountConnections`).
    pub account_connections: u64,
    /// How long a connection's seat holds without a renewal, seconds: three rechecks (`3 * limits.wsRecheckSecs`), so two
    /// missed rechecks lose nothing and a crashed edge leaks a seat for at most this long.
    pub ws_lease_secs: i64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            iat_past: 300,
            iat_future: 60,
            max_stream_lifetime: 900,
            ws_ticket_max_lifetime: 3600,
            rate_window_secs: 60,
            key_requests: 600,
            address_requests: 6000,
            unknown_key_secs: 5,
            shed_entries: 10_000,
            record_cache_entries: 10_000,
            record_cache_secs: 60,
            key_connections: 8,
            account_connections: 32,
            ws_lease_secs: 90,
        }
    }
}

/// What the request says, as the decision sees it.
#[derive(Clone, Copy, Debug)]
pub struct ReqView<'a> {
    /// The method.
    pub method: &'a str,
    /// The client's address, as the edge believes it (`client_ip`). `None` counts nothing against an address.
    pub addr: Option<IpAddr>,
    /// The path, as the edge received it.
    pub path: &'a str,
    /// The query, if any.
    pub query: Option<&'a str>,
    /// `Request-Signature`.
    pub request_signature: Option<&'a str>,
    /// `Stream-Header`.
    pub stream_header: Option<&'a str>,
    /// `Content-Type`.
    pub content_type: Option<&'a str>,
    /// Whether a body follows.
    pub has_body: bool,
    /// The declared length, if the client gave one.
    pub content_length: Option<u64>,
}

/// A WebSocket handshake, as the decision sees it.
#[derive(Clone, Copy, Debug)]
pub struct WsView<'a> {
    /// The client's address, as the edge believes it.
    pub addr: Option<IpAddr>,
    /// The path the client asked to upgrade.
    pub path: &'a str,
    /// The `Origin` header, if the client sent one.
    pub origin: Option<&'a str>,
    /// The ticket: base64url of the `COSE_Sign1` that came in `Sec-WebSocket-Protocol`.
    pub ticket: &'a str,
    /// The audience the route signs for.
    pub audience: &'a str,
}

/// What a verified handshake gives the connection: who signed, the key that signs every message, the connection's id and
/// the end of its life.
#[derive(Clone, Debug)]
pub struct WsGrant {
    /// Who signed the ticket.
    pub identity: Identity,
    /// The key id.
    pub kid: Vec<u8>,
    /// The key. The record's, as of the handshake.
    pub key: Key,
    /// The connection's id (see [`cose::connection_id`]).
    pub connection: [u8; cose::CONNECTION_ID_LEN],
    /// The earlier of the ticket's `exp` and the certificate's end, seconds.
    pub ends_at: i64,
}

/// What the route lets through.
#[derive(Clone, Copy, Debug)]
pub struct Policy<'a> {
    /// The audience a request signature is made for.
    pub audience: &'a str,
    /// The largest buffered body.
    pub max_body: u64,
    /// The largest signed stream (the stream form's total).
    pub max_stream: u64,
}

/// A credential a route takes (ADR-0077).
#[derive(Clone, Copy, Debug, serde::Deserialize, schemars::JsonSchema, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum AuthMode {
    /// A COSE request signature or signed body, against the sealed records (ADR-0068).
    Signature,
    /// An access token bound to a key, with its DPoP proof (RFC 9449).
    Dpop,
    /// An access token from the identity provider, not bound to a key.
    Bearer,
}

impl AuthMode {
    /// The word of the file, of `x-edge-auth` and of the logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Signature => "signature",
            Self::Dpop => "dpop",
            Self::Bearer => "bearer",
        }
    }

    /// Whether the mode checks an access token.
    #[must_use]
    pub const fn takes_token(self) -> bool {
        matches!(self, Self::Dpop | Self::Bearer)
    }
}

/// Who the request is for, as the credential that passed says (ADR-0077: the stamp every service reads).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    /// The credential that passed.
    pub auth: AuthMode,
    /// The person.
    pub sub: String,
    /// The device (`signature` only; empty for a token).
    pub device: String,
    /// `phone`, `desktop`, `web` or `agent`.
    pub kind: String,
    /// The key id, in hex (`signature` only; empty for a token).
    pub kid: String,
    /// The OAuth client the token was issued to (`bearer`, `dpop`).
    pub client: Option<String>,
    /// The token's `scope`, when it has one.
    pub scope: Option<String>,
    /// The token's `auth_time`, when it has one: when the person last signed in.
    pub auth_time: Option<i64>,
    /// The thumbprint of the DPoP proof's key (`dpop`).
    pub jkt: Option<String>,
    /// The token's `roles`, checked against the closed shape of `adam_service::auth::edge::valid_role` (`bearer`, `dpop`, on a route that stamps
    /// them). Empty for a signature and for a route that does not stamp roles.
    pub roles: Box<[String]>,
}

/// The outcome of the decision on the headers.
pub enum Plan {
    /// Decided: nothing more to read.
    Done(Identity),
    /// Read the body (at most `max`), then call [`Pending::finish`].
    Buffer(Box<Pending>),
    /// The body is a signed stream: pass it through [`StreamBody`] and forward what verifies.
    Stream(Box<StreamPlan>),
    /// The body is a single signed message: read it whole (at most `max`), then call [`PendingMessage::finish`].
    Message(Box<PendingMessage>),
}

/// A single message waiting for its body: the media type is checked, the message itself is not read yet.
pub struct PendingMessage {
    media_type: String,
    method: String,
    path: String,
    max_body: u64,
    /// The most bytes of the message to read.
    pub max: u64,
}

/// A verified single message.
pub struct SignedMessage {
    /// Who signed.
    pub identity: Identity,
    /// The signed content's type, for the upstream.
    pub content_type: String,
    /// The content, with the COSE framing removed.
    pub body: Vec<u8>,
}

/// A request signature waiting for its body's hash.
pub struct Pending {
    msg: Msg,
    record: Arc<KeyRecord>,
    audience: String,
    method: String,
    path: String,
    query: Option<String>,
    /// The largest body to read.
    pub max: u64,
}

/// A signed stream, decided on its header.
pub struct StreamPlan {
    /// Who signed.
    pub identity: Identity,
    /// The signed content's type, for the upstream.
    pub content_type: String,
    /// The body verifier.
    pub body: StreamBody,
}

/// The decision's dependencies.
#[derive(Clone)]
pub struct Verifier {
    store: Arc<dyn CredentialStore>,
    replay: Arc<dyn ReplayStore>,
    rates: Arc<dyn RateStore>,
    clock: Arc<dyn Clock>,
    idp: Arc<Vec<Key>>,
    limits: Limits,
    /// Public keys no record may carry: the published test keys of the vectors, which anyone with repository access holds.
    refused_keys: Arc<Vec<Vec<u8>>>,
    /// Key ids Redis has no record for, for `limits.unknown_key_secs`.
    unknown: Shed,
    /// Keys found over their limit, until their window ends.
    limited_keys: Shed,
    /// Address buckets found over their limit, until their window ends.
    limited_addrs: Shed,
    /// Lookups under way, one per key id, so concurrent requests for one key id make one call.
    lookups: Lookups,
    /// Records opened under `idp`, by key id. Belongs to this list of seal keys: every method that
    /// changes the list starts a new one.
    opened: RecordCache,
}

type LookupCell = Arc<OnceCell<Result<Lookup, StoreError>>>;
type Lookups = Arc<Mutex<HashMap<Vec<u8>, LookupCell>>>;

/// Takes a lookup's entry out of the map when the request is done with it, however it ends (answered, timed out, dropped).
struct LookupEntry {
    map: Lookups,
    kid: Vec<u8>,
    cell: LookupCell,
}

impl Drop for LookupEntry {
    fn drop(&mut self) {
        let same = |m: &mut HashMap<Vec<u8>, LookupCell>, kid: &[u8], cell: &LookupCell| {
            if m.get(kid).is_some_and(|c| Arc::ptr_eq(c, cell)) {
                m.remove(kid);
            }
        };
        if let Ok(mut m) = self.map.try_lock() {
            same(&mut m, &self.kid, &self.cell);
        } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let (map, kid, cell) = (self.map.clone(), self.kid.clone(), self.cell.clone());
            handle.spawn(async move {
                same(&mut *map.lock().await, &kid, &cell);
            });
        }
    }
}

impl Verifier {
    /// A verifier that trusts records sealed by `idp`.
    #[must_use]
    pub fn new(
        store: Arc<dyn CredentialStore>,
        replay: Arc<dyn ReplayStore>,
        rates: Arc<dyn RateStore>,
        clock: Arc<dyn Clock>,
        idp: Key,
        limits: Limits,
    ) -> Self {
        Self {
            store,
            replay,
            rates,
            clock,
            idp: Arc::new(vec![idp]),
            limits,
            refused_keys: Arc::new(Vec::new()),
            unknown: Shed::new(limits.shed_entries),
            limited_keys: Shed::new(limits.shed_entries),
            limited_addrs: Shed::new(limits.shed_entries),
            lookups: Arc::new(Mutex::new(HashMap::new())),
            opened: RecordCache::new(limits.record_cache_entries, limits.record_cache_secs),
        }
    }

    /// More keys that may seal a record, beside the first: the identity provider's old and new key while it rotates (ADR-0059).
    #[must_use]
    pub fn with_extra_seal_keys(mut self, keys: Vec<Key>) -> Self {
        let mut all = (*self.idp).clone();
        all.extend(keys);
        self.idp = Arc::new(all);
        // A record opened under the old list must not be served under the new one: start empty.
        self.opened = RecordCache::new(
            self.limits.record_cache_entries,
            self.limits.record_cache_secs,
        );
        self
    }

    /// Refuse every record whose public key is one of `keys`, even one properly sealed: a published key must never verify.
    #[must_use]
    pub fn with_refused_keys(mut self, keys: Vec<Vec<u8>>) -> Self {
        self.refused_keys = Arc::new(keys);
        self
    }

    /// How many opened records the verifier holds now (for tests and metrics).
    #[must_use]
    pub fn opened_records(&self) -> usize {
        self.opened.len()
    }

    /// The clock the verifier reads.
    #[must_use]
    pub fn now(&self) -> i64 {
        self.clock.now()
    }

    /// Whether the store answers.
    pub async fn ready(&self) -> bool {
        self.store.ping().await.is_ok()
    }

    /// Decide on the headers.
    ///
    /// # Errors
    /// The [`Reason`] the request is refused for.
    pub async fn admit(&self, v: &ReqView<'_>, policy: &Policy<'_>) -> Result<Plan, Reason> {
        if v.request_signature.is_none()
            && v.stream_header.is_none()
            && !is_signed_body(v.content_type)
        {
            // no credential: nothing here reaches Redis, so there is nothing to count or to shed
            return Err(Reason::Missing);
        }
        self.counted_for(v.addr, self.admit_credential(v, policy))
            .await
    }

    /// Run `decide` and the address count together (the wait is the longer of the two), after the address's refusal list.
    pub async fn counted_for<T>(
        &self,
        addr: Option<IpAddr>,
        decide: impl std::future::Future<Output = Result<T, Reason>>,
    ) -> Result<T, Reason> {
        let Some(addr) = addr else {
            return decide.await;
        };
        let bucket = address_bucket(addr);
        let now = self.clock.now();
        if self.limited_addrs.contains(bucket.as_bytes(), now).await {
            return Err(Reason::RateLimited(Rule::PerAddress));
        }
        // the count and the record are fetched together: the wait is the longer of the two
        let (counted, decided) = tokio::join!(self.count_address(&bucket, now), decide);
        counted?;
        decided
    }

    /// Decide on a WebSocket handshake: the ticket's size and strict decode, its window, the sealed record, its signature over
    /// the audience, the path and the `Origin`, and only then the one-time claim. The ticket costs a Redis round trip like a
    /// request does, and the address is counted beside it.
    ///
    /// # Errors
    /// The [`Reason`] the handshake is refused for.
    pub async fn admit_ws(&self, v: &WsView<'_>) -> Result<WsGrant, Reason> {
        let Some(addr) = v.addr else {
            return self.admit_ticket(v).await;
        };
        let bucket = address_bucket(addr);
        let now = self.clock.now();
        if self.limited_addrs.contains(bucket.as_bytes(), now).await {
            return Err(Reason::RateLimited(Rule::PerAddress));
        }
        let (counted, decided) =
            tokio::join!(self.count_address(&bucket, now), self.admit_ticket(v));
        if let Err(reason) = counted {
            // the ticket's claim may have taken a seat meanwhile: give it back, or it would hold until its lease ends
            if let Ok(grant) = &decided {
                let _ = self.release(grant).await;
            }
            return Err(reason);
        }
        decided
    }

    async fn admit_ticket(&self, v: &WsView<'_>) -> Result<WsGrant, Reason> {
        if v.ticket.len() > MAX_TICKET_B64 {
            return Err(Reason::Malformed);
        }
        let raw = URL_SAFE_NO_PAD
            .decode(v.ticket)
            .map_err(|_| Reason::Malformed)?;
        let msg = cose::parse(&raw, true)?;
        let exp = msg
            .payload
            .as_deref()
            .and_then(strict)
            .as_ref()
            .and_then(as_int)
            .ok_or(Reason::Malformed)?;
        let now = self.clock.now();
        if now > exp || msg.iat > now + self.limits.iat_future {
            return Err(Reason::Expired);
        }
        if exp - now > self.limits.ws_ticket_max_lifetime {
            return Err(Reason::Malformed);
        }
        let record = self.record(&msg.kid).await?;
        msg.verify(
            &record.key,
            USE_WS_TICKET,
            ticket_context(v.audience, v.path, v.origin),
        )?;
        let ends_at = exp.min(record.not_after);
        let connection = connection_id(&raw);
        // a ticket's claim has its own space (`ws:` before the nonce), so a request's nonce cannot spend it
        let claimed = [b"ws:".as_slice(), &msg.nonce].concat();
        let seat = Seat {
            sub: &record.sub,
            kid: &msg.kid,
            connection: &connection,
        };
        self.claim_ticket(&claimed, exp, seat, ends_at).await?;
        Ok(WsGrant {
            identity: identity(&msg.kid, &record),
            kid: msg.kid.clone(),
            key: record.key.clone(),
            connection,
            ends_at,
        })
    }

    /// The lease of a seat whose connection ends at `ends_at`, from now.
    fn lease(&self, ends_at: i64) -> Lease {
        let now = self.clock.now();
        let secs = self.limits.ws_lease_secs.max(1);
        Lease {
            now,
            until: ends_at.min(now.saturating_add(secs)),
            secs: u64::try_from(secs).unwrap_or(1),
        }
    }

    /// The ticket's claim and the connection's seat, one atomic round trip. The checks in the order a request's claim makes
    /// them, then the two caps: a replay, a denial, the key's request limit, the key's connections, the person's.
    async fn claim_ticket(
        &self,
        nonce: &[u8],
        exp: i64,
        seat: Seat<'_>,
        ends_at: i64,
    ) -> Result<(), Reason> {
        let id = [seat.kid, nonce].concat();
        let lease = self.lease(ends_at);
        let window = Window::at(lease.now, self.limits.rate_window_secs);
        let caps = Caps {
            key_requests: self.limits.key_requests,
            key_connections: self.limits.key_connections,
            account_connections: self.limits.account_connections,
        };
        let opened = self
            .replay
            .claim_connection(TicketClaim {
                id: &id,
                ttl: self.replay_ttl(exp),
                window,
                seat,
                lease,
                caps,
            })
            .await
            .map_err(|_| Reason::Unavailable)?;
        let claim = opened.claim;
        if !claim.fresh {
            return Err(Reason::Replayed);
        }
        if claim.sub_denied || claim.kid_denied {
            return Err(Reason::Revoked);
        }
        if claim.key_hits > caps.key_requests {
            self.limited_keys
                .insert(seat.kid, window.end(), lease.now)
                .await;
            return Err(Reason::RateLimited(Rule::PerKey));
        }
        if opened.key_connections >= caps.key_connections {
            return Err(Reason::RateLimited(Rule::KeyConnections));
        }
        if opened.account_connections >= caps.account_connections {
            return Err(Reason::RateLimited(Rule::AccountConnections));
        }
        if opened.admitted {
            Ok(())
        } else {
            // every check passed and the store still wrote nothing: it does not keep its contract, so fail closed
            Err(Reason::Unavailable)
        }
    }

    /// Whether the person or the key is revoked now, and the connection's seat renewed for another lease. One Redis round
    /// trip, in the person's slot.
    ///
    /// # Errors
    /// [`Reason::Unavailable`] when the store does not answer.
    pub async fn recheck(&self, grant: &WsGrant) -> Result<bool, Reason> {
        self.replay
            .renew_connection(seat_of(grant), self.lease(grant.ends_at))
            .await
            .map_err(|_| Reason::Unavailable)
    }

    /// Give the connection's seat back: it closed.
    ///
    /// # Errors
    /// [`Reason::Unavailable`] when the store does not answer. The seat's lease then frees it.
    pub async fn release(&self, grant: &WsGrant) -> Result<(), Reason> {
        self.replay
            .release_connection(seat_of(grant))
            .await
            .map_err(|_| Reason::Unavailable)
    }

    async fn count_address(&self, bucket: &str, now: i64) -> Result<(), Reason> {
        let window = Window::at(now, self.limits.rate_window_secs);
        let hits = self
            .rates
            .hit_address(bucket, window)
            .await
            .map_err(|_| Reason::Unavailable)?;
        if hits > self.limits.address_requests {
            self.limited_addrs
                .insert(bucket.as_bytes(), window.end(), now)
                .await;
            return Err(Reason::RateLimited(Rule::PerAddress));
        }
        Ok(())
    }

    async fn admit_credential(&self, v: &ReqView<'_>, policy: &Policy<'_>) -> Result<Plan, Reason> {
        match (v.request_signature, v.stream_header) {
            (None, None) if is_signed_body(v.content_type) => admit_message(v, policy),
            (None, None) => Err(Reason::Missing),
            (Some(_), Some(_)) => Err(Reason::Malformed),
            (Some(sig), None) => self.admit_request(v, policy, sig).await,
            (None, Some(sh)) => self.admit_stream(v, policy, sh).await,
        }
    }

    /// One call to the store for `kid`, shared by every request that asks while it is under way. An unknown key id is
    /// remembered for `limits.unknown_key_secs` before the call is released, so the next request does not ask again.
    async fn lookup_shared(&self, kid: &[u8]) -> Result<Lookup, StoreError> {
        let cell = self
            .lookups
            .lock()
            .await
            .entry(kid.to_vec())
            .or_default()
            .clone();
        let _entry = LookupEntry {
            map: self.lookups.clone(),
            kid: kid.to_vec(),
            cell: cell.clone(),
        };
        cell.get_or_init(|| async {
            let found = self.store.lookup(kid).await;
            if let Ok(l) = &found
                && l.sealed.is_none()
            {
                let now = self.clock.now();
                self.unknown
                    .insert(kid, now + self.limits.unknown_key_secs, now)
                    .await;
            }
            found
        })
        .await
        .clone()
    }

    /// The record of a request key.
    async fn record(&self, kid: &[u8]) -> Result<Arc<KeyRecord>, Reason> {
        self.record_for(kid, PURPOSE_REQUEST).await
    }

    /// The sealed record of `kid` for a key of `purpose`.
    async fn record_for(&self, kid: &[u8], purpose: i64) -> Result<Arc<KeyRecord>, Reason> {
        let now = self.clock.now();
        if self.limited_keys.contains(kid, now).await {
            return Err(Reason::RateLimited(Rule::PerKey));
        }
        if self.unknown.contains(kid, now).await {
            return Err(Reason::UnknownKey);
        }
        let now = self.clock.now();
        if let Some(hit) = self.opened.get(kid, now).await {
            // a hit: the person is known before Redis is asked anything, and the one question that follows (the claim) reads
            // both denylists
            return self.usable(hit, now, purpose);
        }
        let found = self
            .lookup_shared(kid)
            .await
            .map_err(|_| Reason::Unavailable)?;
        let sealed = found.sealed.ok_or(Reason::UnknownKey)?;
        let record = self.open_sealed(kid, &sealed).await?;
        self.usable(record, now, purpose)
    }

    /// The checks every request makes of a record, kept or just opened.
    fn usable(
        &self,
        record: Arc<KeyRecord>,
        now: i64,
        purpose: i64,
    ) -> Result<Arc<KeyRecord>, Reason> {
        if self.refused_keys.contains(&record.key.public) {
            return Err(Reason::UnknownKey);
        }
        if record.purpose != purpose {
            return Err(Reason::BadChain);
        }
        if now < record.not_before || now > record.not_after {
            return Err(Reason::Expired);
        }
        Ok(record)
    }

    /// The record `sealed` holds for `kid`, by checking the seal under each of the identity provider's keys. Only a verified seal is
    /// kept.
    async fn open_sealed(&self, kid: &[u8], sealed: &[u8]) -> Result<Arc<KeyRecord>, Reason> {
        let record = Arc::new(
            self.idp
                .iter()
                .find_map(|k| open(kid, sealed, k).ok())
                .ok_or(Reason::UnknownKey)?,
        );
        self.opened
            .put(kid, Arc::clone(&record), self.clock.now())
            .await;
        Ok(record)
    }

    /// How long a claim of a credential valid until `valid_until` lives: as long as it could be replayed, and a margin.
    fn replay_ttl(&self, valid_until: i64) -> Duration {
        let left = valid_until
            .saturating_sub(self.clock.now())
            .saturating_add(REPLAY_MARGIN_SECS)
            .max(1);
        Duration::from_secs(u64::try_from(left).unwrap_or(1))
    }

    /// Claim a DPoP proof's `jti` for the proof key `jkt` until `valid_until`, in the person's slot, in one round trip with
    /// the person's denylist and the proof key's request count (ADR-0077). Its claims have their own space (`dpop:` before
    /// the key), so neither a request's nonce nor a ticket can spend one.
    ///
    /// # Errors
    /// [`Reason::Replayed`], [`Reason::Revoked`], [`Reason::RateLimited`] or [`Reason::Unavailable`].
    pub async fn claim_proof(
        &self,
        jkt: &str,
        jti: &str,
        valid_until: i64,
        sub: &str,
    ) -> Result<(), Reason> {
        let key = [b"dpop:".as_slice(), jkt.as_bytes()].concat();
        if self.limited_keys.contains(&key, self.clock.now()).await {
            return Err(Reason::RateLimited(Rule::PerKey));
        }
        self.claim(&key, jti.as_bytes(), valid_until, sub).await
    }

    /// Count one request of `sub` on `route` and refuse it over `max` in the current window (ADR-0077).
    ///
    /// # Errors
    /// [`Reason::RateLimited`] with [`Rule::PerAccount`], or [`Reason::Unavailable`] when the store does not answer.
    pub async fn count_account(&self, sub: &str, route: &str, max: u64) -> Result<(), Reason> {
        let window = Window::at(self.clock.now(), self.limits.rate_window_secs);
        let hits = self
            .rates
            .hit_account(sub, route, window)
            .await
            .map_err(|_| Reason::Unavailable)?;
        if hits > max {
            return Err(Reason::RateLimited(Rule::PerAccount));
        }
        Ok(())
    }

    /// The record of the key that signed a prompt envelope (ADR-0034, use 2): purpose `prompt`, issued by the devices'
    /// class, of one of `kinds`, inside its validity, and neither the key nor the person denylisted. Nothing is claimed or
    /// counted: an envelope is meant to be shown again until it expires. The caller checks the signature with
    /// [`cose::Msg::verify`] and [`cose::USE_PROMPT`].
    ///
    /// # Errors
    /// [`Reason::UnknownKey`], [`Reason::BadChain`] (wrong purpose, issuer class or kind), [`Reason::Expired`],
    /// [`Reason::Revoked`], or [`Reason::Unavailable`] when the store does not answer.
    pub async fn prompt_record(
        &self,
        kid: &[u8],
        kinds: &[&str],
    ) -> Result<Arc<KeyRecord>, Reason> {
        let record = self.record_for(kid, PURPOSE_PROMPT).await?;
        if record.issuer_class != ISSUER_DEVICES || !kinds.contains(&record.kind.as_str()) {
            return Err(Reason::BadChain);
        }
        if self
            .replay
            .denied(&record.sub, kid)
            .await
            .map_err(|_| Reason::Unavailable)?
        {
            return Err(Reason::Revoked);
        }
        Ok(record)
    }

    /// The verifier's time and size limits.
    #[must_use]
    pub fn limits(&self) -> Limits {
        self.limits
    }

    async fn claim(
        &self,
        kid: &[u8],
        nonce: &[u8],
        valid_until: i64,
        sub: &str,
    ) -> Result<(), Reason> {
        let ttl = self.replay_ttl(valid_until);
        let id = [kid, nonce].concat();
        let now = self.clock.now();
        let window = Window::at(now, self.limits.rate_window_secs);
        let claim = self
            .replay
            .claim(&id, ttl, sub, KeyHit { kid, window })
            .await
            .map_err(|_| Reason::Unavailable)?;
        if !claim.fresh {
            return Err(Reason::Replayed);
        }
        if claim.sub_denied || claim.kid_denied {
            return Err(Reason::Revoked);
        }
        if claim.key_hits > self.limits.key_requests {
            self.limited_keys.insert(kid, window.end(), now).await;
            return Err(Reason::RateLimited(Rule::PerKey));
        }
        Ok(())
    }

    async fn admit_request(
        &self,
        v: &ReqView<'_>,
        policy: &Policy<'_>,
        header: &str,
    ) -> Result<Plan, Reason> {
        if header.len() > MAX_SIGNATURE_B64 {
            return Err(Reason::Malformed);
        }
        let raw = URL_SAFE_NO_PAD
            .decode(header)
            .map_err(|_| Reason::Malformed)?;
        let msg = cose::parse(&raw, false)?;
        let now = self.clock.now();
        if msg.iat < now - self.limits.iat_past || msg.iat > now + self.limits.iat_future {
            return Err(Reason::Expired);
        }
        let record = self.record(&msg.kid).await?;
        let pending = Pending {
            msg,
            record,
            audience: policy.audience.to_owned(),
            method: v.method.to_owned(),
            path: v.path.to_owned(),
            query: v.query.map(str::to_owned),
            max: policy.max_body,
        };
        if v.has_body {
            if v.content_length.is_some_and(|n| n > policy.max_body) {
                return Err(Reason::TooLarge);
            }
            return Ok(Plan::Buffer(Box::new(pending)));
        }
        pending.finish(self, &[]).await.map(Plan::Done)
    }

    async fn admit_stream(
        &self,
        v: &ReqView<'_>,
        policy: &Policy<'_>,
        header: &str,
    ) -> Result<Plan, Reason> {
        // the media type before Redis: a body of another wire never costs a lookup
        check_media_type(v.content_type)?;
        if header.len() > MAX_HEADER_B64 {
            return Err(Reason::Malformed);
        }
        let declared = URL_SAFE_NO_PAD
            .decode(header)
            .map_err(|_| Reason::Malformed)?;
        let incoming = Incoming::parse(&declared)?;
        // `Stream-Header` holds a stream's items 0 and 1: a single message has no header and never travels in one
        if incoming.form() != Form::Stream {
            return Err(Reason::Malformed);
        }
        let record = self.record(incoming.kid()).await?;
        let now = self.clock.now();
        let Verified::Stream(hdr) = incoming.verify(
            &record.key,
            &expect(v, now, self.limits.max_stream_lifetime, policy.max_stream),
        )?
        else {
            return Err(Reason::Malformed);
        };
        self.claim(incoming.kid(), &hdr.nonce, hdr.exp, &record.sub)
            .await?;
        let identity = identity(incoming.kid(), &record);
        let content_type = hdr.content_type.clone();
        Ok(Plan::Stream(Box::new(StreamPlan {
            identity,
            content_type,
            body: StreamBody::new(hdr, record.key.clone(), policy.max_stream),
        })))
    }
}

/// The media type of a signed body, before anything is read: `application/vnd.another.cose+cbor-seq; v=1` and nothing else.
fn check_media_type(content_type: Option<&str>) -> Result<(), Reason> {
    MediaType::parse(content_type.unwrap_or(""))
        .map(|_| ())
        .map_err(|_| Reason::UnsupportedMediaType)
}

/// What the request says, for the codec's checks against the signed claims.
fn expect<'a>(v: &ReqView<'a>, now: i64, max_lifetime: i64, max_total: u64) -> Expect<'a> {
    Expect {
        media_type: v.content_type.unwrap_or(""),
        method: v.method,
        path: v.path,
        now,
        max_lifetime,
        max_total,
    }
}

/// The decision on the headers of a single message: the media type, the size the body declares, and that a body follows.
fn admit_message(v: &ReqView<'_>, policy: &Policy<'_>) -> Result<Plan, Reason> {
    check_media_type(v.content_type)?;
    if !v.has_body {
        return Err(Reason::Malformed);
    }
    let max = MAX_MESSAGE_WIRE.min(policy.max_body);
    if v.content_length.is_some_and(|n| n > max) {
        return Err(Reason::TooLarge);
    }
    Ok(Plan::Message(Box::new(PendingMessage {
        media_type: v.content_type.unwrap_or("").to_owned(),
        method: v.method.to_owned(),
        path: v.path.to_owned(),
        max_body: policy.max_body,
        max,
    })))
}

impl PendingMessage {
    /// The message is in: read it, find its key, check the signature, the claims and the configuration, then claim the nonce.
    ///
    /// # Errors
    /// [`Reason::Malformed`] (not a single message, or a malformed one), [`Reason::UnknownKey`], [`Reason::BadSignature`],
    /// [`Reason::Expired`], [`Reason::Oversize`], [`Reason::TooLarge`], [`Reason::Replayed`], [`Reason::Revoked`] or
    /// [`Reason::Unavailable`].
    pub async fn finish(self, verifier: &Verifier, body: &[u8]) -> Result<SignedMessage, Reason> {
        if body.len() as u64 > self.max {
            return Err(Reason::TooLarge);
        }
        let incoming = Incoming::parse(body)?;
        // a stream's head is in `Stream-Header`; a body that starts like a stream, with none, has no signed head to decide on
        if incoming.form() != Form::Message {
            return Err(Reason::Malformed);
        }
        let record = verifier.record(incoming.kid()).await?;
        let now = verifier.clock.now();
        let view = ReqView {
            method: &self.method,
            addr: None,
            path: &self.path,
            query: None,
            request_signature: None,
            stream_header: None,
            content_type: Some(&self.media_type),
            has_body: true,
            content_length: None,
        };
        let Verified::Message(message) = incoming.verify(
            &record.key,
            &expect(
                &view,
                now,
                verifier.limits.max_stream_lifetime,
                self.max_body,
            ),
        )?
        else {
            return Err(Reason::Malformed);
        };
        verifier
            .claim(incoming.kid(), &message.nonce, message.exp, &record.sub)
            .await?;
        Ok(SignedMessage {
            identity: identity(incoming.kid(), &record),
            content_type: message.content_type,
            body: message.body,
        })
    }
}

fn seat_of(grant: &WsGrant) -> Seat<'_> {
    Seat {
        sub: &grant.identity.sub,
        kid: &grant.kid,
        connection: &grant.connection,
    }
}

fn identity(kid: &[u8], record: &KeyRecord) -> Identity {
    Identity {
        auth: AuthMode::Signature,
        sub: record.sub.clone(),
        device: record.device.clone(),
        kind: record.kind.clone(),
        kid: hex::encode(kid),
        client: None,
        scope: None,
        auth_time: None,
        jkt: None,
        roles: Box::default(),
    }
}

impl Pending {
    /// The body is in: check the signature over its hash, then claim the nonce.
    ///
    /// # Errors
    /// [`Reason::BadSignature`] when the body is not the one signed, [`Reason::Replayed`], [`Reason::Revoked`] or
    /// [`Reason::Unavailable`].
    pub async fn finish(self, verifier: &Verifier, body: &[u8]) -> Result<Identity, Reason> {
        self.msg.verify(
            &self.record.key,
            USE_REQUEST,
            request_context(
                &self.audience,
                &self.method,
                &self.path,
                self.query.as_deref(),
                &sha256(body),
            ),
        )?;
        verifier
            .claim(
                &self.msg.kid,
                &self.msg.nonce,
                self.msg.iat + verifier.limits.iat_past,
                &self.record.sub,
            )
            .await?;
        Ok(identity(&self.msg.kid, &self.record))
    }
}

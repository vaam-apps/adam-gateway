//! Why a signed request was refused. No error holds the value it refused (a header, a path, a key). The HTTP answer a reason
//! gets is the caller's choice: the edge gives each a class (`another_edge::error::Class`), the model gateway a problem.

/// The closed set of reasons. They go to the log and to the metrics, never into the response. The names are the vectors':
/// `docs/adr/vectors/cose-signatures/README.md`, "Refusal reasons".
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Reason {
    /// No credential header.
    Missing,
    /// The bytes are not the deterministic encoding the profile requires.
    Malformed,
    /// Outside its time window.
    Expired,
    /// The signature does not verify.
    BadSignature,
    /// The `(kid, nonce)` was seen.
    Replayed,
    /// The body is not the one the credential covers, or the two copies of a header differ.
    Mismatch,
    /// No sealed record for the `kid`, or its seal is not the identity provider's.
    UnknownKey,
    /// `deny:<kid>` or `deny:sub:<sub>` is set.
    Revoked,
    /// The key's purpose or holder is not the one the call needs (the vectors call it `bad_chain`).
    BadChain,
    /// A stream ended before its final chunk.
    Truncated,
    /// A stream's chunk index is not the next one.
    OutOfOrder,
    /// The `Content-Type` is not `application/vnd.another.cose+cbor-seq; v=1`: an unknown `v`, another parameter, or the type
    /// of the wire before it. The caller answers 415.
    UnsupportedMediaType,
    /// A stream's item 0 is not the configuration its header's protected header signs the hash of.
    ConfigMismatch,
    /// A stream has no item 0: its first item is the header.
    MissingConfig,
    /// A chunk is over the stream's chunk size.
    Oversize,
    /// The body is over the route's limit.
    TooLarge,
    /// Redis or another dependency did not answer.
    Unavailable,
    /// Verification took longer than the budget.
    Timeout,
    /// The edge holds as many streams as `limits.maxStreams` allows, so it takes no new one (it ends none).
    Saturated,
    /// The caller is over the named rate limit for the current window (429).
    RateLimited(Rule),
    /// A WebSocket handshake's `Origin` is not on the route's allow-list (403).
    BadOrigin,
}

/// The rate limits and the connection caps, by the name every log line and metric uses. A closed set: a new rule must be named here, so no limit can
/// refuse a request under a name nobody can look up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Rule {
    /// Too many requests signed by one key (`limits.keyRequestsPerWindow`).
    PerKey,
    /// Too many requests from one address (`limits.addressRequestsPerWindow`).
    PerAddress,
    /// Too many requests of one person on one route (`routes[].accountRequestsPerWindow`, ADR-0077).
    PerAccount,
    /// Too many open WebSocket connections of one key (`limits.keyConnections`).
    KeyConnections,
    /// Too many open WebSocket connections of one person, over all their keys (`limits.accountConnections`).
    AccountConnections,
}

impl Rule {
    /// The rule's name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PerKey => "per_key",
            Self::PerAddress => "per_address",
            Self::PerAccount => "per_account",
            Self::KeyConnections => "key_connections",
            Self::AccountConnections => "account_connections",
        }
    }

    /// Whether the rule caps open connections, not requests in a window: no window ends it, a connection that closes does.
    #[must_use]
    pub const fn caps_connections(self) -> bool {
        matches!(self, Self::KeyConnections | Self::AccountConnections)
    }
}

impl Reason {
    /// The label every log line and metric uses.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Malformed => "malformed",
            Self::Expired => "expired",
            Self::BadSignature => "bad_signature",
            Self::Replayed => "replayed",
            Self::Mismatch => "mismatch",
            Self::UnknownKey => "unknown_key",
            Self::Revoked => "revoked",
            Self::BadChain => "bad_chain",
            Self::Truncated => "truncated",
            Self::OutOfOrder => "out_of_order",
            Self::UnsupportedMediaType => "unsupported_media_type",
            Self::ConfigMismatch => "config_mismatch",
            Self::MissingConfig => "missing_config",
            Self::Oversize => "oversize",
            Self::TooLarge => "too_large",
            Self::Unavailable => "unavailable",
            Self::Timeout => "timeout",
            Self::Saturated => "saturated",
            Self::RateLimited(_) => "rate_limited",
            Self::BadOrigin => "bad_origin",
        }
    }

    /// The rate limit that refused the request, if one did.
    #[must_use]
    pub const fn rule(self) -> Option<Rule> {
        match self {
            Self::RateLimited(rule) => Some(rule),
            _ => None,
        }
    }
}

/// A dependency (Redis) could not answer.
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("the store did not answer")]
pub struct StoreError;

impl From<adam_cose_stream::Error> for Reason {
    fn from(e: adam_cose_stream::Error) -> Self {
        use adam_cose_stream::Error as E;
        match e {
            E::Malformed => Self::Malformed,
            E::Expired => Self::Expired,
            E::BadSignature => Self::BadSignature,
            E::Mismatch => Self::Mismatch,
            E::Truncated => Self::Truncated,
            E::OutOfOrder => Self::OutOfOrder,
            E::Oversize => Self::Oversize,
            E::TooLarge => Self::TooLarge,
            E::UnsupportedMediaType => Self::UnsupportedMediaType,
            E::ConfigMismatch => Self::ConfigMismatch,
            E::MissingConfig => Self::MissingConfig,
        }
    }
}

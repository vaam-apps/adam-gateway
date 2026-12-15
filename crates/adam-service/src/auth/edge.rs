//! The person as the edge stamped them (ADR-0075, ADR-0077 decision 6).
//!
//! The edge checks the app's credential (a request signature, or the identity provider's access token with or without a DPoP
//! proof), strips every identity header a client sent and stamps its own:
//!
//! | Header | Value |
//! |---|---|
//! | `x-edge-verified` | `1` |
//! | `x-edge-sub`, `x-account-id` | the person's id, the same value in both |
//! | `x-edge-kind` | `phone`, `desktop`, `web` or `agent` |
//! | `x-edge-auth` | `signature`, `bearer` or `dpop`: which credential the edge checked |
//! | `x-edge-device`, `x-edge-kid` | the device and the key id (a signature) |
//! | `x-edge-client`, `x-edge-auth-time` | the token's `client_id` and `auth_time` (a token) |
//! | `x-edge-roles` | the token's `roles`, comma-separated, only on a route with `stampRoles` (a token; see [`valid_role`]) |
//!
//! A service behind the edge (or behind the BFF, which forwards the same headers) **checks no credential of the
//! person**: the owner, 2026-12-03, "The BFF doesn't check anything if the edge does the work", and services never
//! check identity again. Who may send a stamp at all is the network's decision: the service's NetworkPolicy admits the
//! edge's pods (or the BFF's, where the BFF is the caller), and the CNI enforces it. Nothing here reads a peer address
//! (the owner, 2026-12-03: "Remove trustedPeers or similar from backend configs. Let's trust CNI for that.").
//!
//! [`Stamp::read`] fails closed on the stamp itself: a stamp that is not one verified caller, a kind this version does not
//! know, or a header sent twice is refused, never read in part.
//!
//! # The service stamp
//!
//! A service inside the cluster calls another with the same headers and no token (the owner, 2026-12-03: "Drop tokens,
//! trust CNI"): `x-edge-verified: 1`, `x-edge-sub: svc:<name>` and `x-edge-kind: svc`, nothing else ([`service_headers`]).
//! The callee trusts it because its NetworkPolicy admits the named callers only. The two shapes never mix: a subject that
//! starts with `svc:` is a service and needs the kind `svc`, and the kind `svc` needs such a subject. The edge never
//! stamps `svc` (it refuses `svc:` subjects, ADR-0077), so a request from outside the cluster cannot carry one.

use axum::http::HeaderMap;

/// `1` on every request the edge verified.
pub const VERIFIED: &str = "x-edge-verified";
/// The person the edge verified.
pub const SUB: &str = "x-edge-sub";
/// The account that pays: the edge stamps the person's own id here too.
pub const ACCOUNT: &str = "x-account-id";
/// The kind of client.
pub const KIND: &str = "x-edge-kind";
/// The credential the edge checked: `signature`, `bearer` or `dpop`.
pub const AUTH: &str = "x-edge-auth";
/// The device whose key signed.
pub const DEVICE: &str = "x-edge-device";
/// The id of the key that signed, in hex.
pub const KID: &str = "x-edge-kid";
/// The OAuth client the person's token was issued to.
pub const CLIENT: &str = "x-edge-client";
/// When the person last signed in (the token's `auth_time`), in seconds since the epoch.
pub const AUTH_TIME: &str = "x-edge-auth-time";

/// The token's `roles`, comma-separated, when the route stamps them.
pub const ROLES: &str = "x-edge-roles";

/// The longest subject taken: the identity provider's `sub` is at most 255 bytes (OIDC Core 2).
const MAX_SUB_BYTES: usize = 255;
/// The longest device id, key id or client id taken.
const MAX_FIELD_BYTES: usize = 128;
/// The most roles a stamp may carry.
pub const MAX_ROLES: usize = 32;

/// Whether `role` may travel in `x-edge-roles`: 1 to 64 bytes of `a-z`, `0-9`, `_`, `:`, `.` and `-`. The comma is the
/// list's separator, so no role holds one. The edge refuses a token whose role is not of this shape; the stamp reader
/// refuses a header that holds one.
#[must_use]
pub fn valid_role(role: &str) -> bool {
    (1..=64).contains(&role.len())
        && role.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b':' | b'.' | b'-')
        })
}

/// The kind of client the edge names in `x-edge-kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EdgeKind {
    /// iOS and Android, from the stores.
    Phone,
    /// The Android app handed out directly, outside the stores (`phone-direct`).
    PhoneDirect,
    /// macOS, Windows and Linux.
    Desktop,
    /// The web app.
    Web,
    /// A cloud agent's key.
    Agent,
    /// A service inside the cluster, calling as itself (`svc`): never stamped by the edge.
    Service,
}

impl EdgeKind {
    /// The value the edge writes.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Phone => "phone",
            Self::PhoneDirect => "phone-direct",
            Self::Desktop => "desktop",
            Self::Web => "web",
            Self::Agent => "agent",
            Self::Service => "svc",
        }
    }

    /// The kind the edge wrote, exactly: no case folding, no other spelling.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "phone" => Some(Self::Phone),
            "phone-direct" => Some(Self::PhoneDirect),
            "desktop" => Some(Self::Desktop),
            "web" => Some(Self::Web),
            "agent" => Some(Self::Agent),
            "svc" => Some(Self::Service),
            _ => None,
        }
    }
}

/// Which credential the edge checked (`x-edge-auth`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeAuth {
    /// A request signature or a signed body of a device key (ADR-0068).
    Signature,
    /// the identity provider's access token (ADR-0077 decision 4).
    Bearer,
    /// The same with its DPoP proof (ADR-0077 decision 5).
    Dpop,
}

impl EdgeAuth {
    /// The value the edge writes.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Signature => "signature",
            Self::Bearer => "bearer",
            Self::Dpop => "dpop",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "signature" => Some(Self::Signature),
            "bearer" => Some(Self::Bearer),
            "dpop" => Some(Self::Dpop),
            _ => None,
        }
    }
}

/// Why a stamp was refused. Carries no header value (ADR-0025).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StampError {
    /// Not one verified person: `x-edge-verified` is not `1`, the subject is missing, blank, too long, holds a control
    /// character or names a service, `x-account-id` names someone else, or a header is sent twice.
    #[error("the edge's stamp does not name one verified person")]
    Malformed,
    /// `x-edge-kind` is missing or not a kind this version knows.
    #[error("the edge's stamp names no known kind of client")]
    UnknownKind,
}

/// The person, as the edge stamped them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stamp {
    /// `x-edge-sub`: the person's user id, which is also their personal account id (ADR-0006).
    pub sub: String,
    /// `x-edge-kind`.
    pub kind: EdgeKind,
    /// `x-edge-auth`, when stamped. The BFF forwards no `x-edge-auth`.
    pub auth: Option<EdgeAuth>,
    /// `x-edge-device`, when stamped.
    pub device: Option<String>,
    /// `x-edge-kid`, when stamped.
    pub kid: Option<String>,
    /// `x-edge-client`, when stamped.
    pub client: Option<String>,
    /// `x-edge-auth-time`, when stamped.
    pub auth_time: Option<i64>,
    /// `x-edge-roles`: the token's roles, each [`valid_role`], at most [`MAX_ROLES`]; empty when not stamped.
    pub roles: Vec<String>,
}

/// Whether the request carries any part of a stamp: then it is read as one, and refused if it is not a whole one.
#[must_use]
pub fn is_stamped(headers: &HeaderMap) -> bool {
    [VERIFIED, SUB, ACCOUNT]
        .into_iter()
        .any(|name| headers.contains_key(name))
}

/// A value of the stamp that is text of a closed shape: not blank, no control character, at most `max` bytes.
fn clean(value: &str, max: usize) -> Option<&str> {
    let trimmed = value.trim();
    (!trimmed.is_empty() && value.len() <= max && !value.chars().any(char::is_control))
        .then_some(trimmed)
}

/// The one value of `name`: `Ok(None)` when absent, refused when sent twice or not text.
fn one<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, StampError> {
    let mut all = headers.get_all(name).iter();
    let Some(first) = all.next() else {
        return Ok(None);
    };
    if all.next().is_some() {
        return Err(StampError::Malformed);
    }
    first.to_str().map(Some).map_err(|_| StampError::Malformed)
}

/// An optional field of a closed shape.
fn field(headers: &HeaderMap, name: &str) -> Result<Option<String>, StampError> {
    match one(headers, name)? {
        None => Ok(None),
        Some(value) => clean(value, MAX_FIELD_BYTES)
            .map(|v| Some(v.to_owned()))
            .ok_or(StampError::Malformed),
    }
}

/// The roles of `x-edge-roles`: none when absent; else a comma-separated list of at most [`MAX_ROLES`] [`valid_role`]s,
/// with no empty item. A header that is anything else is refused, never read in part.
fn roles(headers: &HeaderMap) -> Result<Vec<String>, StampError> {
    let Some(value) = one(headers, ROLES)? else {
        return Ok(Vec::new());
    };
    let list: Vec<&str> = value.split(',').collect();
    if list.len() > MAX_ROLES || !list.iter().all(|r| valid_role(r)) {
        return Err(StampError::Malformed);
    }
    Ok(list.into_iter().map(str::to_owned).collect())
}

impl Stamp {
    /// The stamp of a request: `Ok(None)` when it carries none ([`is_stamped`] is false).
    ///
    /// # Errors
    /// The [`StampError`] that says why the headers are not the edge's word for one person.
    pub fn read(headers: &HeaderMap) -> Result<Option<Self>, StampError> {
        if !is_stamped(headers) {
            return Ok(None);
        }
        if one(headers, VERIFIED)? != Some("1") {
            return Err(StampError::Malformed);
        }
        let sub = one(headers, SUB)?
            .and_then(|sub| clean(sub, MAX_SUB_BYTES))
            .ok_or(StampError::Malformed)?;
        let kind = one(headers, KIND)?
            .and_then(EdgeKind::parse)
            .ok_or(StampError::UnknownKind)?;
        // A person's id never starts like a service's (the identity provider mints CUID2s), and a service names itself `svc:<name>`
        // with the kind `svc` and nothing else: no account, device, key, client or sign-in.
        if kind == EdgeKind::Service {
            if !sub.strip_prefix("svc:").is_some_and(valid_service_name)
                || [ACCOUNT, AUTH, DEVICE, KID, CLIENT, AUTH_TIME, ROLES]
                    .into_iter()
                    .any(|name| headers.contains_key(name))
            {
                return Err(StampError::Malformed);
            }
            return Ok(Some(Self::service(sub)));
        }
        if sub.starts_with("svc:") {
            return Err(StampError::Malformed);
        }
        if let Some(account) = one(headers, ACCOUNT)?
            && account.trim() != sub
        {
            return Err(StampError::Malformed);
        }
        let auth = match one(headers, AUTH)? {
            None => None,
            Some(value) => Some(EdgeAuth::parse(value).ok_or(StampError::Malformed)?),
        };
        let auth_time = match one(headers, AUTH_TIME)? {
            None => None,
            Some(value) => Some(value.parse::<i64>().map_err(|_| StampError::Malformed)?),
        };
        Ok(Some(Self {
            sub: sub.to_owned(),
            kind,
            auth,
            device: field(headers, DEVICE)?,
            kid: field(headers, KID)?,
            client: field(headers, CLIENT)?,
            auth_time,
            roles: roles(headers)?,
        }))
    }

    /// Whether this is a service's stamp (`x-edge-kind: svc`).
    #[must_use]
    pub fn is_service(&self) -> bool {
        self.kind == EdgeKind::Service
    }

    fn service(sub: &str) -> Self {
        Self {
            sub: sub.to_owned(),
            kind: EdgeKind::Service,
            auth: None,
            device: None,
            kid: None,
            client: None,
            auth_time: None,
            roles: Vec::new(),
        }
    }

    /// The headers that carry this stamp on to another service: the edge's own names and values.
    #[must_use]
    pub fn headers(&self) -> Vec<(&'static str, String)> {
        if self.is_service() {
            return service_headers(&self.sub);
        }
        let mut headers = vec![
            (VERIFIED, "1".to_owned()),
            (SUB, self.sub.clone()),
            (ACCOUNT, self.sub.clone()),
            (KIND, self.kind.as_str().to_owned()),
        ];
        if let Some(auth) = self.auth {
            headers.push((AUTH, auth.as_str().to_owned()));
        }
        for (name, value) in [
            (DEVICE, &self.device),
            (KID, &self.kid),
            (CLIENT, &self.client),
        ] {
            if let Some(value) = value {
                headers.push((name, value.clone()));
            }
        }
        if let Some(at) = self.auth_time {
            headers.push((AUTH_TIME, at.to_string()));
        }
        if !self.roles.is_empty() {
            headers.push((ROLES, self.roles.join(",")));
        }
        headers
    }
}

/// A service's name after `svc:`: 1 to 63 of lowercase letters, digits and `-`.
fn valid_service_name(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The service stamp of `client` (`svc:<name>`), which a service sends on every call to another service inside the
/// cluster, with no token: `x-edge-verified: 1`, `x-edge-sub: <client>`, `x-edge-kind: svc`.
///
/// # Panics
/// Never for a name this crate's callers write; a malformed one is a programming error, caught by their tests.
#[must_use]
pub fn service_headers(client: &str) -> Vec<(&'static str, String)> {
    assert!(
        client.strip_prefix("svc:").is_some_and(valid_service_name),
        "a service names itself svc:<name>"
    );
    vec![
        (VERIFIED, "1".to_owned()),
        (SUB, client.to_owned()),
        (KIND, EdgeKind::Service.as_str().to_owned()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.append(*name, HeaderValue::from_str(value).unwrap());
        }
        headers
    }

    fn full(kind: &str) -> Vec<(&'static str, String)> {
        vec![
            (VERIFIED, "1".to_owned()),
            (SUB, "user-1".to_owned()),
            (ACCOUNT, "user-1".to_owned()),
            (KIND, kind.to_owned()),
            (AUTH, "signature".to_owned()),
            (DEVICE, "dev-1".to_owned()),
            (KID, "abcd".to_owned()),
        ]
    }

    fn map(pairs: &[(&'static str, String)]) -> HeaderMap {
        let borrowed: Vec<(&'static str, &str)> =
            pairs.iter().map(|(n, v)| (*n, v.as_str())).collect();
        headers(&borrowed)
    }

    #[test]
    fn no_stamp_is_none() {
        assert_eq!(Stamp::read(&HeaderMap::new()), Ok(None));
        assert_eq!(
            Stamp::read(&headers(&[("authorization", "Bearer t")])),
            Ok(None)
        );
    }

    #[test]
    fn a_whole_stamp_is_the_person_and_their_kind() {
        for (text, kind) in [
            ("phone", EdgeKind::Phone),
            ("phone-direct", EdgeKind::PhoneDirect),
            ("desktop", EdgeKind::Desktop),
            ("web", EdgeKind::Web),
            ("agent", EdgeKind::Agent),
        ] {
            let stamp = Stamp::read(&map(&full(text))).unwrap().unwrap();
            assert_eq!(stamp.sub, "user-1");
            assert_eq!(stamp.kind, kind);
            assert_eq!(stamp.auth, Some(EdgeAuth::Signature));
            assert_eq!(stamp.device.as_deref(), Some("dev-1"));
            assert_eq!(stamp.kid.as_deref(), Some("abcd"));
        }
    }

    #[test]
    fn a_token_stamp_carries_the_client_and_the_sign_in_time() {
        let stamp = Stamp::read(&headers(&[
            (VERIFIED, "1"),
            (SUB, "user-1"),
            (KIND, "web"),
            (AUTH, "dpop"),
            (CLIENT, "another-web"),
            (AUTH_TIME, "1764720000"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(stamp.auth, Some(EdgeAuth::Dpop));
        assert_eq!(stamp.client.as_deref(), Some("another-web"));
        assert_eq!(stamp.auth_time, Some(1_764_720_000));
        assert_eq!(stamp.device, None);
    }

    #[test]
    fn a_stamp_that_is_not_one_verified_person_is_refused() {
        let long = "x".repeat(MAX_SUB_BYTES + 1);
        let cases: [&[(&'static str, &str)]; 11] = [
            &[(VERIFIED, "0"), (SUB, "u"), (KIND, "phone")],
            &[(SUB, "u"), (KIND, "phone")],
            &[(ACCOUNT, "u"), (KIND, "phone")],
            &[(VERIFIED, "1"), (KIND, "phone")],
            &[(VERIFIED, "1"), (SUB, "  "), (KIND, "phone")],
            &[(VERIFIED, "1"), (SUB, &long), (KIND, "phone")],
            &[(VERIFIED, "1"), (SUB, "svc:commerce"), (KIND, "phone")],
            &[(VERIFIED, "1"), (SUB, "u"), (ACCOUNT, "v"), (KIND, "phone")],
            &[(VERIFIED, "1"), (SUB, "u"), (SUB, "v"), (KIND, "phone")],
            &[(VERIFIED, "1"), (SUB, "u"), (DEVICE, ""), (KIND, "phone")],
            &[
                (VERIFIED, "1"),
                (SUB, "u"),
                (AUTH_TIME, "soon"),
                (KIND, "phone"),
            ],
        ];
        for case in cases {
            assert_eq!(
                Stamp::read(&headers(case)),
                Err(StampError::Malformed),
                "{case:?}"
            );
        }
        assert_eq!(
            Stamp::read(&headers(&[
                (VERIFIED, "1"),
                (SUB, "u"),
                (KIND, "web"),
                (AUTH, "basic")
            ])),
            Err(StampError::Malformed)
        );
    }

    #[test]
    fn a_service_stamp_is_the_service_and_nothing_else() {
        let stamp = Stamp::read(&map(&service_headers("svc:staff")))
            .unwrap()
            .unwrap();
        assert!(stamp.is_service());
        assert_eq!(stamp.sub, "svc:staff");
        assert_eq!(Stamp::read(&map(&stamp.headers())).unwrap().unwrap(), stamp);
        let refused: [&[(&'static str, &str)]; 6] = [
            &[(VERIFIED, "1"), (SUB, "staff"), (KIND, "svc")],
            &[(VERIFIED, "1"), (SUB, "svc:"), (KIND, "svc")],
            &[(VERIFIED, "1"), (SUB, "svc:Staff"), (KIND, "svc")],
            &[
                (VERIFIED, "1"),
                (SUB, "svc:staff"),
                (ACCOUNT, "svc:staff"),
                (KIND, "svc"),
            ],
            &[
                (VERIFIED, "1"),
                (SUB, "svc:staff"),
                (DEVICE, "d"),
                (KIND, "svc"),
            ],
            &[(VERIFIED, "1"), (SUB, "svc:staff"), (KIND, "web")],
        ];
        for case in refused {
            assert_eq!(
                Stamp::read(&headers(case)),
                Err(StampError::Malformed),
                "{case:?}"
            );
        }
    }

    #[test]
    fn a_kind_this_version_does_not_know_is_refused() {
        for kind in ["tv", "PHONE", ""] {
            assert_eq!(
                Stamp::read(&map(&full(kind))),
                Err(StampError::UnknownKind),
                "{kind}"
            );
        }
        assert_eq!(
            Stamp::read(&headers(&[(VERIFIED, "1"), (SUB, "u")])),
            Err(StampError::UnknownKind)
        );
    }

    #[test]
    fn the_forwarded_stamp_reads_back_the_same() {
        let stamp = Stamp::read(&headers(&[
            (VERIFIED, "1"),
            (SUB, "user-1"),
            (KIND, "desktop"),
            (AUTH, "bearer"),
            (CLIENT, "another-direct"),
            (AUTH_TIME, "42"),
        ]))
        .unwrap()
        .unwrap();
        let again = Stamp::read(&map(&stamp.headers())).unwrap().unwrap();
        assert_eq!(again, stamp);
    }
}

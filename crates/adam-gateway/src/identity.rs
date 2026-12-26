//! Who is calling, on the edge path. The edge (ADR-0068) verifies the COSE signature and stamps `x-edge-verified` and the
//! account header, and this port reads them. It trusts **those headers and no others**: not `Authorization`, not
//! the prompt headers (they mean something only on the signed-agent path, [`crate::signed_agents`], where
//! the gateway checks the signatures itself). The edge removes every `x-edge-*`
//! a client sends and refuses a request that fails verification, so a request that carries
//! `x-edge-verified: 1` passed it. Reaching the gateway without passing the edge is a network question
//! (a NetworkPolicy that admits the edge's pods alone), the boundary ADR-0026 draws for the other services.

use async_trait::async_trait;
use axum::http::{HeaderMap, HeaderName};

/// The defaults, the names the edge stamps (ADR-0068). The file may name others.
pub const DEFAULT_VERIFIED: &str = "x-edge-verified";
/// The default value of the verified header.
pub const DEFAULT_VERIFIED_VALUE: &str = "1";
/// The default account header (ADR-0058, decision 1). The edge stamps it, with the value of `x-edge-sub`, on a
/// verified request, and removes any `x-account-id` a client sent.
pub const DEFAULT_ACCOUNT: &str = "x-account-id";
/// The default client header: the kind of client that signed.
pub const DEFAULT_CLIENT: &str = "x-edge-kind";

/// The caller, as the edge states it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caller {
    /// The account the spend is booked to.
    pub account_id: String,
    /// The person the verified token names (its `sub`), only where the gateway verified the token itself: on the signed path, the
    /// `sub` of the person's prompt record. The edge path has none, whatever headers it carries: a person's own model key is looked
    /// up by this and by nothing else, never by the account (an organisation's spend may use it), a header or a body.
    pub person_id: Option<String>,
    /// The kind of client that signed, when the edge stamped one. It rides on the usage record as `azp`.
    pub azp: Option<String>,
    /// The thread the person's signed prompt names. Only a signed agent's call has one ([`crate::signed_agents`]); it goes
    /// to the log and the usage event, and pays for nothing.
    pub thread_id: Option<String>,
    /// The message the person's signed prompt names. Same use as `thread_id`.
    pub message_id: Option<String>,
    /// The shared project the call counts for ([`crate::project`]). Its owner then pays, and never `account_id`, which stays
    /// the person who sent it. Only the signed path sets one.
    pub project: Option<crate::project::ProjectCall>,
}

/// Whose spend a call is, for the usage record and the debit: what [`Caller::billed`] answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Billed {
    /// The account that pays.
    pub account_id: String,
    /// The project it is spent in, and who spent it there.
    pub project: Option<crate::usage::ProjectUse>,
    /// The kind of client that signed.
    pub azp: Option<String>,
    /// The thread; never for a project.
    pub thread_id: Option<String>,
    /// The message; never for a project.
    pub message_id: Option<String>,
}

impl Caller {
    /// Under what the gateway keeps this call's state (stored responses, background runs, the routing key): the person, or the
    /// person in one project. So a response of a project is not found from the person's own chats, nor the other way round,
    /// and it stays theirs when the project changes owner.
    #[must_use]
    pub fn scope(&self) -> String {
        match &self.project {
            None => self.account_id.clone(),
            Some(call) => format!("{}:{PROJECT_SCOPE}{}", self.account_id, call.pledge.project),
        }
    }

    /// The person whose own model keys this call may use: the verified person who spends their own account. In a project
    /// everything counts for its owner, so nobody's own key is used there.
    #[must_use]
    pub fn own_person(&self) -> Option<&str> {
        self.person_id
            .as_deref()
            .filter(|person| self.project.is_none() && *person == self.account_id)
    }

    /// Whose spend the call is. A project's owner sees what each person spent and never in which chat, and a usage record is
    /// filed under the account that pays: so the record of a project call names neither the thread nor the message.
    #[must_use]
    pub fn billed(self) -> Billed {
        match self.project {
            None => Billed {
                account_id: self.account_id,
                project: None,
                azp: self.azp,
                thread_id: self.thread_id,
                message_id: self.message_id,
            },
            Some(call) => Billed {
                account_id: call.owner,
                project: Some(crate::usage::ProjectUse {
                    project_id: call.pledge.project,
                    member_id: self.account_id,
                    currency: call.pledge.currency,
                }),
                azp: self.azp,
                thread_id: None,
                message_id: None,
            },
        }
    }
}

/// What stands between a person and a project's id in [`Caller::scope`].
pub const PROJECT_SCOPE: &str = "project:";

/// Why no caller could be read. Carries nothing the request held.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum IdentityError {
    /// The edge's verified header is absent or not `1`, or the person is absent, empty, `-`, too long,
    /// or holds a character an id never has.
    #[error("no usable caller identity")]
    Missing,
}

/// The identity port.
#[async_trait]
pub trait CallerIdentity: Send + Sync {
    /// The caller of a request, from its headers.
    ///
    /// # Errors
    /// [`IdentityError::Missing`] when there is none: the call is refused, never made anonymously.
    async fn caller(&self, headers: &HeaderMap) -> Result<Caller, IdentityError>;
}

/// An id is at most 128 characters of `A-Z a-z 0-9 _ . : @ -`, and not just `-`: it goes into a log
/// line and a usage event.
#[must_use]
pub fn usable(value: &str) -> bool {
    !value.is_empty()
        && value != "-"
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'@' | b'-'))
}

fn read(headers: &HeaderMap, name: &HeaderName) -> Option<String> {
    let value = headers.get(name)?.to_str().ok()?;
    usable(value).then(|| value.to_owned())
}

/// The first adapter: the headers the edge stamps on a verified request. Their names are the file's.
#[derive(Clone, Debug)]
pub struct EdgeHeaders {
    verified: HeaderName,
    verified_value: String,
    account: HeaderName,
    client: Option<HeaderName>,
}

impl EdgeHeaders {
    /// A request is a caller only when `verified` is present exactly once with `verified_value`; the
    /// account is read from `account` and the client, when given, from `client`.
    #[must_use]
    pub fn new(
        verified: HeaderName,
        verified_value: String,
        account: HeaderName,
        client: Option<HeaderName>,
    ) -> Self {
        Self {
            verified,
            verified_value,
            account,
            client,
        }
    }

    /// The names the edge stamps by default.
    #[must_use]
    pub fn edge_defaults() -> Self {
        Self::new(
            HeaderName::from_static(DEFAULT_VERIFIED),
            DEFAULT_VERIFIED_VALUE.to_owned(),
            HeaderName::from_static(DEFAULT_ACCOUNT),
            Some(HeaderName::from_static(DEFAULT_CLIENT)),
        )
    }
}

#[async_trait]
impl CallerIdentity for EdgeHeaders {
    async fn caller(&self, headers: &HeaderMap) -> Result<Caller, IdentityError> {
        // Exactly one verified header, with the expected value: a duplicate is not what the edge writes.
        let mut verified = headers.get_all(&self.verified).iter();
        match (verified.next(), verified.next()) {
            (Some(value), None) if value.as_bytes() == self.verified_value.as_bytes() => {}
            _ => return Err(IdentityError::Missing),
        }
        let account_id = read(headers, &self.account).ok_or(IdentityError::Missing)?;
        let azp = self.client.as_ref().and_then(|name| read(headers, name));
        Ok(Caller {
            account_id,
            person_id: None,
            azp,
            thread_id: None,
            message_id: None,
            project: None,
        })
    }
}

/// **Local development only**, and only when the file says `identity.mode: open`: a request with no
/// edge headers is one fixed account instead of being refused. Edge headers, when present, are still
/// read. A deployment never sets it, and the process logs a warning at start.
#[derive(Clone, Debug)]
pub struct OpenForDevelopment {
    inner: EdgeHeaders,
}

/// The account an open gateway gives a request that names none.
pub const OPEN_ACCOUNT: &str = "local-dev";

impl OpenForDevelopment {
    /// Read the edge's headers when they are there, and fall back to [`OPEN_ACCOUNT`].
    #[must_use]
    pub fn new(inner: EdgeHeaders) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl CallerIdentity for OpenForDevelopment {
    async fn caller(&self, headers: &HeaderMap) -> Result<Caller, IdentityError> {
        Ok(self.inner.caller(headers).await.unwrap_or(Caller {
            account_id: OPEN_ACCOUNT.to_owned(),
            person_id: None,
            azp: None,
            thread_id: None,
            message_id: None,
            project: None,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                HeaderName::from_static(name),
                value.parse().expect("header value"),
            );
        }
        map
    }

    fn edge() -> EdgeHeaders {
        EdgeHeaders::edge_defaults()
    }

    const GOOD: [(&str, &str); 3] = [
        ("x-edge-verified", "1"),
        ("x-account-id", "acc_01"),
        ("x-edge-kind", "phone"),
    ];

    #[tokio::test]
    async fn the_person_and_the_kind_are_read() {
        let caller = edge().caller(&headers(&GOOD)).await.expect("caller");
        assert_eq!(caller.account_id, "acc_01");
        assert_eq!(caller.azp.as_deref(), Some("phone"));
    }

    #[tokio::test]
    async fn only_the_edge_headers_name_a_caller() {
        // The old names, an Authorization and a run id are nothing here.
        for pair in [
            ("x-account-id", "acc_1"),
            ("x-oidc-azp", "app"),
            ("authorization", "Bearer abc"),
            ("x-run-id", "run_1"),
            ("x-edge-sub", "acc_1"),
        ] {
            assert_eq!(
                edge().caller(&headers(&[pair])).await,
                Err(IdentityError::Missing),
                "{pair:?}"
            );
        }
    }

    #[tokio::test]
    async fn unverified_or_malformed_is_a_refusal_never_an_anonymous_caller() {
        for verified in ["", "0", "true", "11", "-"] {
            assert_eq!(
                edge()
                    .caller(&headers(&[
                        ("x-edge-verified", verified),
                        ("x-account-id", "acc_01")
                    ]))
                    .await,
                Err(IdentityError::Missing),
                "{verified:?}"
            );
        }
        for sub in ["", "-", "has space", "a/b", &"x".repeat(129)] {
            assert_eq!(
                edge()
                    .caller(&headers(&[("x-edge-verified", "1"), ("x-account-id", sub)]))
                    .await,
                Err(IdentityError::Missing),
                "{sub:?}"
            );
        }
        assert_eq!(
            edge().caller(&HeaderMap::new()).await,
            Err(IdentityError::Missing)
        );
    }

    #[tokio::test]
    async fn the_person_must_come_in_the_account_header() {
        // Verified, but only `x-edge-sub` is there: this adapter reads the header the file names.
        assert_eq!(
            edge()
                .caller(&headers(&[
                    ("x-edge-verified", "1"),
                    ("x-edge-sub", "acc_1")
                ]))
                .await,
            Err(IdentityError::Missing)
        );
    }

    #[tokio::test]
    async fn two_verified_headers_are_refused() {
        let mut map = headers(&GOOD);
        map.append(
            HeaderName::from_static(DEFAULT_VERIFIED),
            "1".parse().expect("value"),
        );
        assert_eq!(edge().caller(&map).await, Err(IdentityError::Missing));
    }

    #[tokio::test]
    async fn open_mode_gives_a_fixed_account_and_still_reads_the_edge() {
        assert_eq!(
            OpenForDevelopment::new(edge())
                .caller(&HeaderMap::new())
                .await
                .expect("caller")
                .account_id,
            OPEN_ACCOUNT
        );
        assert_eq!(
            OpenForDevelopment::new(edge())
                .caller(&headers(&GOOD))
                .await
                .expect("caller")
                .account_id,
            "acc_01"
        );
    }
}

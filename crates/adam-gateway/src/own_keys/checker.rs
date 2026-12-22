//! The check of a new key against its provider: one `GET` of the provider's model list, which also says which models the key
//! can use.
//!
//! * The host is the provider's fixed one ([`OwnProvider::host`]). Nothing a person or a request says reaches the URL.
//! * A redirect is never followed: a `3xx` is `unreachable`. A key is never sent to a host the list did not name.
//! * The provider's words never leave this module. A failure is one of three classes; the body is read only to tell a
//!   missing credit from a rate limit, and is dropped.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::Value;

use super::provider::{ListWire, OwnProvider};
use super::secret::OwnKey;

/// How long a check waits for the provider.
pub const TIMEOUT: Duration = Duration::from_secs(10);
/// The most of a model list that is read.
const MAX_BODY: usize = 4 * 1024 * 1024;
/// The version header of Anthropic's API.
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Why a check failed. The classes of the contract; nothing of the provider's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckFailure {
    /// The provider answered 401 or 403.
    Auth,
    /// The provider says the key has no credit.
    Quota,
    /// A timeout, a 5xx, a redirect, an answer that is not a model list.
    Unreachable,
}

impl CheckFailure {
    /// The word of the contract.
    #[must_use]
    pub const fn class(self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::Quota => "quota",
            Self::Unreachable => "unreachable",
        }
    }
}

/// The models a provider listed: `(id, display name)`.
pub type Listed = Vec<(String, Option<String>)>;

/// The client of the check.
pub struct Checker {
    http: reqwest::Client,
    bases: HashMap<OwnProvider, String>,
}

impl std::fmt::Debug for Checker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Checker")
    }
}

impl Checker {
    /// The checker of a deployment: each provider's fixed host, `https` only.
    ///
    /// # Errors
    /// The HTTP client could not be built.
    pub fn fixed() -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .connect_timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .https_only(true)
            .build()?;
        let bases = OwnProvider::ALL
            .into_iter()
            .map(|p| (p, p.host().to_owned()))
            .collect();
        Ok(Self { http, bases })
    }

    /// A checker that talks to local stub servers, for tests. No configuration key and no request reaches it: a deployment
    /// builds [`Self::fixed`].
    ///
    /// # Errors
    /// The HTTP client could not be built.
    pub fn for_stub_servers_only(
        bases: HashMap<OwnProvider, String>,
        timeout: Duration,
    ) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .connect_timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()?;
        Ok(Self { http, bases })
    }

    /// The origin this checker asks for `provider`: the provider's fixed host for [`Self::fixed`].
    #[must_use]
    pub fn base(&self, provider: OwnProvider) -> Option<&str> {
        self.bases.get(&provider).map(String::as_str)
    }

    /// The models `key` can use at `provider`.
    ///
    /// # Errors
    /// [`CheckFailure`].
    pub async fn list(&self, provider: OwnProvider, key: &OwnKey) -> Result<Listed, CheckFailure> {
        let base = self.bases.get(&provider).ok_or(CheckFailure::Unreachable)?;
        let url = format!("{}{}", base.trim_end_matches('/'), provider.list_path());
        let request = self.http.get(url);
        let request = match provider.wire() {
            ListWire::Bearer => request.bearer_auth(key.expose()),
            ListWire::Anthropic => request
                .header("x-api-key", key.expose())
                .header("anthropic-version", ANTHROPIC_VERSION),
        };
        let mut response = request
            .send()
            .await
            .map_err(|_| CheckFailure::Unreachable)?;
        let status = response.status().as_u16();
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| CheckFailure::Unreachable)?
        {
            if body.len() + chunk.len() > MAX_BODY {
                return Err(CheckFailure::Unreachable);
            }
            body.extend_from_slice(&chunk);
        }
        match status {
            200 => parse(&body),
            401 | 403 => Err(CheckFailure::Auth),
            402 => Err(CheckFailure::Quota),
            429 if says_no_credit(&body) => Err(CheckFailure::Quota),
            _ => Err(CheckFailure::Unreachable),
        }
    }
}

/// Whether a 429 body says the key has no credit (rather than too many calls).
fn says_no_credit(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    [
        "insufficient_quota",
        "insufficient",
        "credit",
        "billing",
        "quota",
    ]
    .iter()
    .any(|word| text.contains(word))
}

fn parse(body: &[u8]) -> Result<Listed, CheckFailure> {
    let value: Value = serde_json::from_slice(body).map_err(|_| CheckFailure::Unreachable)?;
    let data = value
        .get("data")
        .and_then(Value::as_array)
        .ok_or(CheckFailure::Unreachable)?;
    Ok(data
        .iter()
        .filter_map(|model| {
            let id = model.get("id")?.as_str()?.to_owned();
            let label = ["display_name", "name"]
                .iter()
                .find_map(|k| model.get(*k).and_then(Value::as_str))
                .map(str::to_owned);
            Some((id, label))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_is_read_and_a_bad_one_is_unreachable() {
        let ok = br#"{"data":[{"id":"a","display_name":"A"},{"id":"b","name":"B"},{"id":"c"},{"nope":1}]}"#;
        assert_eq!(
            parse(ok).unwrap(),
            vec![
                ("a".to_owned(), Some("A".to_owned())),
                ("b".to_owned(), Some("B".to_owned())),
                ("c".to_owned(), None)
            ]
        );
        for bad in [&b"[]"[..], b"{}", b"not json", b"{\"data\":3}"] {
            assert_eq!(parse(bad), Err(CheckFailure::Unreachable));
        }
    }

    #[test]
    fn a_429_is_a_quota_only_when_it_says_so() {
        assert!(says_no_credit(
            br#"{"error":{"code":"insufficient_quota"}}"#
        ));
        assert!(!says_no_credit(br#"{"error":{"message":"Slow down"}}"#));
    }
}

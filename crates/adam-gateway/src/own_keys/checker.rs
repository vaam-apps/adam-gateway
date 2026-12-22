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
        let bases = OwnProvider::ALL
            .into_iter()
            .map(|p| (p, p.host().to_owned()))
            .collect();
        Ok(Self {
            http: client_builder(TIMEOUT, true).build()?,
            bases,
        })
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
        Ok(Self {
            http: client_builder(timeout, false).build()?,
            bases,
        })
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
        match provider.wire() {
            ListWire::Bearer => {
                let body = self.fetch(provider, key, &url).await?;
                parse(&body).map(|page| page.models)
            }
            ListWire::Anthropic => {
                // A page of at most 1000, and the next while it says there is more: a key that can use more than a page of models
                // is not cut short, and the number of pages is bounded.
                let mut models = Vec::new();
                let mut after: Option<String> = None;
                for _ in 0..MAX_PAGES {
                    let mut page_url = format!("{url}?limit=1000");
                    if let Some(after) = &after {
                        page_url.push_str("&after_id=");
                        page_url.push_str(&url_safe(after));
                    }
                    let page = parse(&self.fetch(provider, key, &page_url).await?)?;
                    models.extend(page.models);
                    match (page.has_more, page.last_id) {
                        (true, Some(last)) => after = Some(last),
                        _ => return Ok(models),
                    }
                }
                Ok(models)
            }
        }
    }

    /// The `GET` of `url` with the key as the provider reads it. The header that holds the key is marked sensitive, so no debug
    /// output of the request, or of a layer under it, ever prints it. A key that cannot be a header value is no valid key.
    pub(crate) fn request(
        &self,
        provider: OwnProvider,
        key: &OwnKey,
        url: &str,
    ) -> Result<reqwest::Request, CheckFailure> {
        let mut value = reqwest::header::HeaderValue::from_str(&match provider.wire() {
            ListWire::Bearer => format!("Bearer {}", key.expose()),
            ListWire::Anthropic => key.expose().to_owned(),
        })
        .map_err(|_| CheckFailure::Auth)?;
        value.set_sensitive(true);
        let request = self.http.get(url);
        match provider.wire() {
            ListWire::Bearer => request.header(reqwest::header::AUTHORIZATION, value),
            ListWire::Anthropic => request
                .header("x-api-key", value)
                .header("anthropic-version", ANTHROPIC_VERSION),
        }
        .build()
        .map_err(|_| CheckFailure::Unreachable)
    }

    /// One `GET` of `url` with the key as the provider reads it. The body of a pass; a class otherwise. The body of a failure is
    /// read only to tell a missing credit from anything else, and dropped.
    async fn fetch(
        &self,
        provider: OwnProvider,
        key: &OwnKey,
        url: &str,
    ) -> Result<Vec<u8>, CheckFailure> {
        let request = self.request(provider, key, url)?;
        let mut response = self
            .http
            .execute(request)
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
            200 => Ok(body),
            401 | 403 => Err(CheckFailure::Auth),
            402 | 429 if says_no_credit(status, &body) => Err(CheckFailure::Quota),
            // A 3xx (never followed), a 404, a 429 with no code of the provider's that says so, a 5xx.
            _ => Err(CheckFailure::Unreachable),
        }
    }
}

/// The HTTP client of every check, deployment or test: no redirect is followed, no proxy that a process setting names is used (the key
/// goes to the provider's host and nowhere else), and `https` only for a deployment.
fn client_builder(timeout: Duration, https_only: bool) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .https_only(https_only)
}

/// The most pages of Anthropic's list that are read.
const MAX_PAGES: usize = 5;

/// A cursor as a query value: only what an id is made of goes through.
fn url_safe(value: &str) -> String {
    value
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// The provider's own codes that say a key has no credit.
const QUOTA_CODES: [&str; 5] = [
    "insufficient_quota",
    "billing_not_active",
    "billing_hard_limit_reached",
    "insufficient_credits",
    "payment_required",
];

/// Whether a 402 or a 429 carries the provider's own code for "no credit": `error.code` or `error.type` (or the same at the top)
/// is one of [`QUOTA_CODES`], or a 402 names itself with the number 402. A word in a sentence is nothing: a 429 without such a
/// code is a rate limit, which is not the key's fault.
fn says_no_credit(status: u16, body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let object = value
        .get("error")
        .filter(|e| e.is_object())
        .unwrap_or(&value);
    ["code", "type"]
        .iter()
        .filter_map(|name| object.get(*name))
        .any(|field| match field {
            Value::String(text) => QUOTA_CODES.contains(&text.as_str()),
            Value::Number(n) => status == 402 && n.as_u64() == Some(402),
            _ => false,
        })
}

/// One page of a model list.
struct Page {
    models: Listed,
    has_more: bool,
    last_id: Option<String>,
}

/// A page is `{data: [..]}` (`has_more` and `last_id` on Anthropic's) or, as Together answers, the array itself.
fn parse(body: &[u8]) -> Result<Page, CheckFailure> {
    let value: Value = serde_json::from_slice(body).map_err(|_| CheckFailure::Unreachable)?;
    let data = match &value {
        Value::Array(items) => items,
        other => other
            .get("data")
            .and_then(Value::as_array)
            .ok_or(CheckFailure::Unreachable)?,
    };
    let models = data
        .iter()
        .filter_map(|model| {
            let id = model.get("id")?.as_str()?.to_owned();
            let label = ["display_name", "name"]
                .iter()
                .find_map(|k| model.get(*k).and_then(Value::as_str))
                .map(str::to_owned);
            Some((id, label))
        })
        .collect();
    Ok(Page {
        models,
        has_more: value
            .get("has_more")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        last_id: value
            .get("last_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_is_read_in_both_shapes_and_a_bad_one_is_unreachable() {
        let ok = br#"{"data":[{"id":"a","display_name":"A"},{"id":"b","name":"B"},{"id":"c"},{"nope":1}]}"#;
        let want = vec![
            ("a".to_owned(), Some("A".to_owned())),
            ("b".to_owned(), Some("B".to_owned())),
            ("c".to_owned(), None),
        ];
        assert_eq!(parse(ok).unwrap().models, want);
        // Together answers the array itself.
        let bare =
            br#"[{"id":"a","display_name":"A"},{"id":"b","name":"B"},{"id":"c"},{"nope":1}]"#;
        assert_eq!(parse(bare).unwrap().models, want);
        for bad in [&b"{}"[..], b"not json", b"{\"data\":3}", b"3"] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        let page = parse(br#"{"data":[],"has_more":true,"last_id":"z"}"#).unwrap();
        assert!(page.has_more);
        assert_eq!(page.last_id.as_deref(), Some("z"));
    }

    #[test]
    fn quota_needs_the_providers_own_code_not_a_word_in_a_sentence() {
        for (status, body) in [
            (429, r#"{"error":{"code":"insufficient_quota"}}"#),
            (429, r#"{"error":{"type":"insufficient_quota"}}"#),
            (402, r#"{"error":{"code":402,"message":"x"}}"#),
            (402, r#"{"error":{"code":"insufficient_credits"}}"#),
        ] {
            assert!(says_no_credit(status, body.as_bytes()), "{body}");
        }
        for (status, body) in [
            (
                429,
                r#"{"error":{"message":"You exceeded your current quota, insufficient_quota"}}"#,
            ),
            (
                429,
                r#"{"error":{"message":"Slow down","code":"rate_limit_exceeded"}}"#,
            ),
            (429, "insufficient_quota"),
            (429, r#"{"error":{"code":402}}"#),
            (402, "no credit"),
        ] {
            assert!(!says_no_credit(status, body.as_bytes()), "{body}");
        }
    }

    /// The builder of every client ignores the proxies a process setting names: a test that sees a proxy there breaks when `no_proxy`
    /// goes. The control shows the text is what tells the two apart.
    #[test]
    fn the_one_builder_uses_no_proxy_and_follows_no_redirect() {
        let with = format!("{:?}", client_builder(TIMEOUT, true));
        let without = format!(
            "{:?}",
            reqwest::Client::builder().redirect(reqwest::redirect::Policy::none())
        );
        assert_ne!(
            with, without,
            "the Debug of a builder must show its proxy setting"
        );
        let fixed = format!("{:?}", Checker::fixed().unwrap());
        assert_eq!(fixed, "Checker");
        let stub = format!("{:?}", client_builder(Duration::from_secs(1), false));
        assert_eq!(
            with.replace("https_only: true", "https_only: false")
                .replace(&format!("{TIMEOUT:?}"), "1s"),
            stub,
            "the stub client and the deployment's differ only in https and the time"
        );
    }

    #[test]
    fn the_header_that_holds_the_key_is_sensitive() {
        let checker =
            Checker::for_stub_servers_only(HashMap::new(), Duration::from_secs(1)).unwrap();
        let key = OwnKey::new("sk-SENSITIVE".to_owned());
        for (provider, header) in [
            (OwnProvider::Anthropic, "x-api-key"),
            (OwnProvider::Openai, "authorization"),
        ] {
            let request = checker
                .request(provider, &key, "http://127.0.0.1:1/x")
                .unwrap();
            let value = request.headers().get(header).unwrap();
            assert!(value.is_sensitive(), "{header}");
            assert!(!format!("{value:?}").contains("SENSITIVE"), "{header}");
        }
    }

    #[test]
    fn a_cursor_is_escaped() {
        assert_eq!(url_safe("model_1.x-2"), "model_1.x-2");
        assert_eq!(url_safe("a&b=c d"), "a%26b%3Dc%20d");
    }
}

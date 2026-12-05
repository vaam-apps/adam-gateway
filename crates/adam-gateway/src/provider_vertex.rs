//! Anthropic's models on Google Cloud Vertex AI (`upstreamWire: anthropic_vertex`, epic #50, story 3): the same Messages
//! body and event stream as [`crate::provider_anthropic`], over Vertex's transport. Only three things differ, and they are
//! all here: the URL, the body's version field and the credential.
//!
//! Facts *verified 2026-12-05* against Google's "Use Claude" page (docs.cloud.google.com/vertex-ai/generative-ai/docs/
//! partner-models/claude/use-claude) and Anthropic's "Claude on Vertex AI" page
//! (platform.claude.com/docs/en/api/claude-on-vertex-ai):
//!
//! - The call is `POST {host}/v1/projects/{project}/locations/{location}/publishers/anthropic/models/{model}:streamRawPredict`,
//!   or `:rawPredict` for an answer that does not stream.
//! - The host is `{region}-aiplatform.googleapis.com` for a region, `aiplatform.googleapis.com` for `global`, and
//!   `aiplatform.{us|eu}.rep.googleapis.com` for the `us` and `eu` multi-regions (the last from Anthropic's page only).
//! - The model is in the path and not in the body; the body carries `anthropic_version`, `vertex-2023-10-16` on both pages
//!   (Anthropic's page also accepts the API version `2026-10-21`), and no `anthropic-version` header.
//! - The credential is `Authorization: Bearer <OAuth2 access token>`.
//!
//! The access token comes from a Google service account key (the JSON file Google issues, mounted from a Secret) by the
//! JWT bearer grant, *verified 2026-12-05* against Google's "Using OAuth 2.0 for server to server applications" page
//! (developers.google.com/identity/protocols/oauth2/service-account): an RS256 JWT with `iss` (the account's email),
//! `scope`, `aud` (the token endpoint), `iat` and an `exp` at most one hour later, posted form-encoded as
//! `grant_type=urn:ietf:params:oauth:grant-type:jwt-bearer&assertion=<JWT>` to `https://oauth2.googleapis.com/token`, which
//! answers `access_token` and `expires_in`. The key file's fields (`private_key` as a PKCS#8 `BEGIN PRIVATE KEY` block,
//! `client_email`, `private_key_id`, `token_uri`) are *verified 2026-12-05* against Google's "Create and delete service
//! account keys" page. The token is kept until five minutes before it expires and shared by every call of the provider.
//!
//! Not done here: Vertex's `count-tokens:rawPredict` (the page read on 2026-12-05 lists older models only), so the gateway
//! counts input tokens with the catalogue's tokenizer, as for a Chat Completions upstream. The shape of an error Vertex
//! itself answers (an expired token, a missing permission) is *unverified*: an Anthropic-shaped body is reshaped as OpenAI's,
//! any other is passed on as it is.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use adam_service::config::file::SecretString;
use async_trait::async_trait;
use axum::http::HeaderValue;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use serde_json::{Map, Value, json};

use crate::anthropic::{AnthropicSettings, to_messages_request};
use crate::provider::{
    ModelProvider, ProviderError, ProviderTarget, UpstreamRequest, UpstreamResponse,
    UpstreamTransport, UpstreamWire, classify,
};
use crate::provider_anthropic::answer;
use crate::wire::Wire;

/// The body's `anthropic_version` when the file names none: the value both vendors' pages show (*verified 2026-12-05*).
pub const DEFAULT_ANTHROPIC_VERSION: &str = "vertex-2023-10-16";
/// The OAuth2 scope the token is asked for (*verified 2026-12-05*, Google's Vertex AI authentication).
pub const SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
/// Google's token endpoint, used when the key file names no `token_uri` (*verified 2026-12-05*).
pub const DEFAULT_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
/// The JWT bearer grant (RFC 7523), as Google's page spells it (*verified 2026-12-05*).
const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
/// The assertion's lifetime: Google's maximum, one hour (*verified 2026-12-05*).
const ASSERTION_SECS: u64 = 3600;
/// A token is fetched again this long before it expires, so no call goes out with one about to lapse.
const REFRESH_MARGIN: Duration = Duration::from_secs(300);

/// Where the provider's calls go: `vertex.project`, `vertex.region` and the body's version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VertexSettings {
    /// The Google Cloud project id.
    pub project: String,
    /// The location: a region (`us-east5`), a multi-region (`us`, `eu`) or `global`.
    pub region: String,
    /// The body's `anthropic_version`.
    pub anthropic_version: String,
}

/// The host that serves `region`.
#[must_use]
pub fn host(region: &str) -> String {
    match region {
        "global" => "aiplatform.googleapis.com".to_owned(),
        "us" | "eu" => format!("aiplatform.{region}.rep.googleapis.com"),
        _ => format!("{region}-aiplatform.googleapis.com"),
    }
}

/// The API root for `region` (`https://{host}/v1`), what `baseUrl` defaults to for this wire.
#[must_use]
pub fn default_base_url(region: &str) -> String {
    format!("https://{}/v1", host(region))
}

/// Whether `region` is a location the URL can carry: `global`, or lowercase letters, digits and hyphens that start with a
/// letter and do not end with a hyphen (`us`, `eu`, `us-east5`, `europe-west1`).
#[must_use]
pub fn region_is_valid(region: &str) -> bool {
    region.len() <= 63
        && region.starts_with(|c: char| c.is_ascii_lowercase())
        && !region.ends_with('-')
        && region
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Whether `project` is a project id the URL can carry: it starts with a lowercase letter and holds lowercase letters,
/// digits and hyphens, plus `.` and `:` for the older domain-scoped ids (`example.com:project`, *unverified*).
#[must_use]
pub fn project_is_valid(project: &str) -> bool {
    project.len() <= 100
        && project.starts_with(|c: char| c.is_ascii_lowercase())
        && !project.ends_with(['-', '.', ':'])
        && project.chars().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.' || c == ':'
        })
}

/// The URL of one call: `{base_url}/projects/{project}/locations/{region}/publishers/anthropic/models/{model}:{verb}`, the verb
/// `streamRawPredict` when the answer streams and `rawPredict` when it does not. The model is one path segment: a `/`, `?`
/// or `#` in it is escaped, never read as structure.
///
/// # Errors
/// [`ProviderError::Unsupported`] when the model is empty, [`ProviderError::Unreachable`] when `base_url` is not a URL.
pub fn predict_url(
    base_url: &str,
    settings: &VertexSettings,
    model: &str,
    streaming: bool,
) -> Result<reqwest::Url, ProviderError> {
    if model.is_empty() {
        return Err(ProviderError::Unsupported("a request with no model"));
    }
    let verb = if streaming {
        "streamRawPredict"
    } else {
        "rawPredict"
    };
    let mut url = reqwest::Url::parse(base_url).map_err(|_| ProviderError::Unreachable)?;
    url.path_segments_mut()
        .map_err(|()| ProviderError::Unreachable)?
        .pop_if_empty()
        .extend([
            "projects",
            settings.project.as_str(),
            "locations",
            settings.region.as_str(),
            "publishers",
            "anthropic",
            "models",
            &format!("{model}:{verb}"),
        ]);
    Ok(url)
}

/// A Messages body as Vertex takes it: `model` taken out (it goes in the path) and returned, `anthropic_version` added.
/// Everything else is the Messages body as it is.
#[must_use]
pub fn vertex_body(messages: Value, anthropic_version: &str) -> (String, Value) {
    let mut object = match messages {
        Value::Object(object) => object,
        _ => Map::new(),
    };
    let model = match object.remove("model") {
        Some(Value::String(model)) => model,
        _ => String::new(),
    };
    object.insert(
        "anthropic_version".to_owned(),
        Value::String(anthropic_version.to_owned()),
    );
    (model, Value::Object(object))
}

/// A Google service account key, read once at start. Prints its email and token endpoint, never the key.
pub struct ServiceAccount {
    client_email: String,
    key_id: Option<String>,
    token_uri: String,
    key: RsaKeyPair,
}

impl std::fmt::Debug for ServiceAccount {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServiceAccount")
            .field("client_email", &self.client_email)
            .field("token_uri", &self.token_uri)
            .field("key", &"<redacted>")
            .finish()
    }
}

#[derive(serde::Deserialize)]
struct KeyFile {
    #[serde(rename = "type")]
    kind: Option<String>,
    client_email: Option<String>,
    private_key: Option<String>,
    private_key_id: Option<String>,
    token_uri: Option<String>,
}

/// Whether a token endpoint may receive the signed assertion: an `https` URL, or `http` on the loopback interface (a test).
fn token_uri_is_allowed(uri: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(uri) else {
        return false;
    };
    match url.scheme() {
        "https" => url.host_str().is_some(),
        "http" => matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")),
        _ => false,
    }
}

impl ServiceAccount {
    /// Reads a service account key file's text. The reason for a refusal names the field, never a value.
    ///
    /// # Errors
    /// When the text is not a service account key, or its private key is not an RSA key in a PKCS#8 PEM block.
    pub fn from_json(text: &str) -> Result<Self, &'static str> {
        let file: KeyFile = serde_json::from_str(text)
            .map_err(|_| "not a JSON service account key (the file Google issues)")?;
        if file.kind.as_deref().is_some_and(|k| k != "service_account") {
            return Err("`type` is not `service_account`");
        }
        let client_email = file
            .client_email
            .filter(|e| !e.trim().is_empty())
            .ok_or("the key has no `client_email`")?;
        let pem = file.private_key.ok_or("the key has no `private_key`")?;
        let token_uri = file
            .token_uri
            .unwrap_or_else(|| DEFAULT_TOKEN_URI.to_owned());
        if !token_uri_is_allowed(&token_uri) {
            return Err("`token_uri` is not an https URL");
        }
        let body: String = pem
            .trim()
            .strip_prefix("-----BEGIN PRIVATE KEY-----")
            .and_then(|rest| rest.trim_end().strip_suffix("-----END PRIVATE KEY-----"))
            .ok_or("`private_key` is not a PKCS#8 `BEGIN PRIVATE KEY` block")?
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let der = STANDARD
            .decode(body)
            .map_err(|_| "`private_key` is not base64")?;
        let key = RsaKeyPair::from_pkcs8(&der).map_err(|_| "`private_key` is not an RSA key")?;
        Ok(Self {
            client_email,
            key_id: file.private_key_id.filter(|id| !id.is_empty()),
            token_uri,
            key,
        })
    }

    /// The account's email, the assertion's `iss`.
    #[must_use]
    pub fn client_email(&self) -> &str {
        &self.client_email
    }

    /// Where the assertion goes, and its `aud`.
    #[must_use]
    pub fn token_uri(&self) -> &str {
        &self.token_uri
    }

    /// The signed JWT for the bearer grant, issued at `issued_at` (seconds since the epoch) and valid for one hour.
    ///
    /// # Errors
    /// [`ProviderError::Unreachable`] when the key cannot sign (it never could at start: the key was checked).
    pub fn assertion(&self, issued_at: u64) -> Result<String, ProviderError> {
        let mut header = json!({"alg": "RS256", "typ": "JWT"});
        if let Some(id) = &self.key_id {
            header["kid"] = Value::String(id.clone());
        }
        let claims = json!({
            "iss": self.client_email,
            "scope": SCOPE,
            "aud": self.token_uri,
            "iat": issued_at,
            "exp": issued_at + ASSERTION_SECS,
        });
        let signing_input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header.to_string()),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let mut signature = vec![0; self.key.public().modulus_len()];
        self.key
            .sign(
                &RSA_PKCS1_SHA256,
                &ring::rand::SystemRandom::new(),
                signing_input.as_bytes(),
                &mut signature,
            )
            .map_err(|_| ProviderError::Unreachable)?;
        Ok(format!(
            "{signing_input}.{}",
            URL_SAFE_NO_PAD.encode(signature)
        ))
    }
}

struct Cached {
    token: SecretString,
    refresh_at: Instant,
}

/// When a token answered at `now` with `expires_in` seconds is fetched again: [`REFRESH_MARGIN`] before it expires, or
/// half-way through a lifetime shorter than twice the margin.
#[must_use]
pub fn refresh_at(now: Instant, expires_in: Duration) -> Instant {
    now + expires_in - REFRESH_MARGIN.min(expires_in / 2)
}

/// The OAuth2 access tokens of one service account, fetched on demand and kept until shortly before they expire. Every call
/// of the provider shares one; concurrent calls wait for a single fetch.
pub struct TokenSource {
    account: Arc<ServiceAccount>,
    client: reqwest::Client,
    cached: tokio::sync::Mutex<Option<Cached>>,
}

#[derive(serde::Deserialize)]
struct TokenAnswer {
    access_token: String,
    expires_in: Option<u64>,
}

impl TokenSource {
    /// A source for `account`.
    ///
    /// # Errors
    /// When the HTTP client cannot be built.
    pub fn new(account: Arc<ServiceAccount>) -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            // A token endpoint that redirects would carry the assertion elsewhere.
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            account,
            client,
            cached: tokio::sync::Mutex::new(None),
        })
    }

    /// A token that is good for at least a few more minutes: the kept one, or a new one from the token endpoint.
    ///
    /// # Errors
    /// [`ProviderError::Unreachable`] when the token endpoint cannot be reached or refuses the assertion; the reason is
    /// logged with the endpoint's status, never with a body or a token.
    pub async fn token(&self) -> Result<SecretString, ProviderError> {
        let mut cached = self.cached.lock().await;
        if let Some(kept) = cached.as_ref()
            && Instant::now() < kept.refresh_at
        {
            return Ok(kept.token.clone());
        }
        let issued_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let assertion = self.account.assertion(issued_at)?;
        let asked = Instant::now();
        let response = self
            .client
            .post(self.account.token_uri())
            .form(&[
                ("grant_type", GRANT_TYPE),
                ("assertion", assertion.as_str()),
            ])
            .send()
            .await
            .map_err(|error| {
                tracing::warn!(
                    reason = %classify(error),
                    "the token endpoint of a Vertex AI provider could not be reached"
                );
                ProviderError::Unreachable
            })?;
        if !response.status().is_success() {
            tracing::warn!(
                status = response.status().as_u16(),
                "the token endpoint refused a Vertex AI provider's service account"
            );
            return Err(ProviderError::Unreachable);
        }
        let answer: TokenAnswer = response.json().await.map_err(|_| {
            tracing::warn!("the token endpoint of a Vertex AI provider answered no access token");
            ProviderError::Unreachable
        })?;
        let token = SecretString::new(answer.access_token);
        *cached = Some(Cached {
            token: token.clone(),
            refresh_at: refresh_at(
                asked,
                Duration::from_secs(answer.expires_in.unwrap_or(ASSERTION_SECS)),
            ),
        });
        Ok(token)
    }

    /// Forget the kept token, so the next call fetches a new one (after Vertex answered `401`).
    pub async fn forget(&self) {
        *self.cached.lock().await = None;
    }
}

/// A provider that speaks Anthropic's Messages API on Vertex AI.
pub struct AnthropicVertex {
    id: String,
    base_url: String,
    wires: Vec<Wire>,
    settings: AnthropicSettings,
    vertex: VertexSettings,
    tokens: TokenSource,
    target: ProviderTarget,
    client: reqwest::Client,
}

impl AnthropicVertex {
    /// A provider. `base_url` is the API root (normally [`default_base_url`] of the region); `read_timeout` bounds the wait
    /// for each piece of the answer.
    ///
    /// # Errors
    /// When an HTTP client cannot be built.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: String,
        base_url: &str,
        wires: Vec<Wire>,
        account: Arc<ServiceAccount>,
        genai_name: String,
        read_timeout: Duration,
        settings: AnthropicSettings,
        vertex: VertexSettings,
    ) -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(read_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let url = reqwest::Url::parse(base_url).ok();
        let target = ProviderTarget {
            name: genai_name,
            address: url
                .as_ref()
                .and_then(|u| u.host_str())
                .unwrap_or_default()
                .to_owned(),
            port: url
                .as_ref()
                .and_then(reqwest::Url::port_or_known_default)
                .unwrap_or(0),
            transport: UpstreamTransport::Sse,
        };
        Ok(Self {
            id,
            base_url: base_url.trim_end_matches('/').to_owned(),
            wires,
            settings,
            vertex,
            tokens: TokenSource::new(account)?,
            target,
            client,
        })
    }
}

#[async_trait]
impl ModelProvider for AnthropicVertex {
    fn id(&self) -> &str {
        &self.id
    }

    fn speaks(&self, wire: Wire) -> bool {
        self.wires.contains(&wire)
    }

    fn target(&self) -> &ProviderTarget {
        &self.target
    }

    fn upstream_wire(&self) -> UpstreamWire {
        UpstreamWire::AnthropicVertex
    }

    async fn send(
        &self,
        _wire: Wire,
        request: UpstreamRequest,
    ) -> Result<UpstreamResponse, ProviderError> {
        let Ok(Value::Object(body)) = serde_json::from_slice(&request.body) else {
            return Err(ProviderError::Unsupported("the body is not a JSON object"));
        };
        let streaming = body.get("stream").and_then(Value::as_bool) == Some(true);
        let model = body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let messages =
            to_messages_request(&body, &self.settings).map_err(ProviderError::Unsupported)?;
        let (path_model, upstream) = vertex_body(messages, &self.vertex.anthropic_version);
        // The translation always asks Messages for a stream (the answer is rendered from its events), so this is
        // `streamRawPredict`; `rawPredict` stays for a body that does not.
        let upstream_streams = upstream.get("stream").and_then(Value::as_bool) == Some(true);
        let url = predict_url(&self.base_url, &self.vertex, &path_model, upstream_streams)?;
        let token = self.tokens.token().await?;
        let mut bearer = HeaderValue::from_str(&format!("Bearer {}", token.expose()))
            .map_err(|_| ProviderError::Unreachable)?;
        bearer.set_sensitive(true);
        let mut call = self
            .client
            .post(url)
            .header(axum::http::header::CONTENT_TYPE, "application/json");
        for (name, value) in request.headers {
            call = call.header(name, value);
        }
        let response = call
            .header(axum::http::header::AUTHORIZATION, bearer)
            .body(upstream.to_string())
            .send()
            .await
            .map_err(classify)?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            // A token Google no longer takes (revoked, rotated key): the next call asks for a new one.
            self.tokens.forget().await;
        }
        answer(response, streaming, model, body).await
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::sync::atomic::{AtomicUsize, Ordering};

    use aws_lc_rs::encoding::AsDer as _;
    use axum::extract::State;
    use axum::routing::post;

    use super::*;

    fn settings(region: &str) -> VertexSettings {
        VertexSettings {
            project: "example-project".to_owned(),
            region: region.to_owned(),
            anthropic_version: DEFAULT_ANTHROPIC_VERSION.to_owned(),
        }
    }

    /// A service account key made up for the test: a fresh RSA key, as Google's JSON file holds it.
    fn key_file(token_uri: &str) -> String {
        let pair = aws_lc_rs::rsa::KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).unwrap();
        let der: aws_lc_rs::encoding::Pkcs8V1Der<'static> = pair.as_der().unwrap();
        let body = STANDARD.encode(der.as_ref());
        let lines: Vec<&str> = body
            .as_bytes()
            .chunks(64)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect();
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            lines.join("\n")
        );
        json!({
            "type": "service_account",
            "project_id": "example-project",
            "private_key_id": "kid-1",
            "private_key": pem,
            "client_email": "gateway@example-project.iam.gserviceaccount.com",
            "client_id": "1",
            "token_uri": token_uri,
        })
        .to_string()
    }

    #[test]
    fn the_url_names_the_project_the_location_and_the_model_and_the_host_follows_the_region() {
        let regional = predict_url(
            &default_base_url("us-east5"),
            &settings("us-east5"),
            "example-model",
            true,
        )
        .unwrap();
        assert_eq!(
            regional.as_str(),
            "https://us-east5-aiplatform.googleapis.com/v1/projects/example-project/locations/us-east5/publishers/anthropic/models/example-model:streamRawPredict"
        );
        let global = predict_url(
            &default_base_url("global"),
            &settings("global"),
            "example-model",
            false,
        )
        .unwrap();
        assert_eq!(
            global.as_str(),
            "https://aiplatform.googleapis.com/v1/projects/example-project/locations/global/publishers/anthropic/models/example-model:rawPredict"
        );
        assert_eq!(
            default_base_url("eu"),
            "https://aiplatform.eu.rep.googleapis.com/v1"
        );
        // A dated model id keeps its `@`; a `/` cannot add a path segment.
        let dated = predict_url(
            "http://127.0.0.1:9/v1/",
            &settings("global"),
            "example-model@20250101",
            true,
        )
        .unwrap();
        assert!(
            dated
                .path()
                .ends_with("/models/example-model@20250101:streamRawPredict"),
            "{dated}"
        );
        let slash =
            predict_url("http://127.0.0.1:9/v1", &settings("global"), "a/../b", true).unwrap();
        assert!(
            slash
                .path()
                .ends_with("/models/a%2F..%2Fb:streamRawPredict")
        );
        assert_eq!(
            predict_url("http://127.0.0.1:9/v1", &settings("global"), "", true).unwrap_err(),
            ProviderError::Unsupported("a request with no model")
        );
    }

    #[test]
    fn regions_and_projects_are_checked_before_they_reach_a_url() {
        for good in [
            "global",
            "us",
            "eu",
            "us-east5",
            "europe-west1",
            "asia-southeast1",
        ] {
            assert!(region_is_valid(good), "{good}");
        }
        for bad in ["", "US", "us-east5/", "us east5", "-us", "us-", "us.east5"] {
            assert!(!region_is_valid(bad), "{bad}");
        }
        for good in ["example-project", "p123456", "example.com:project"] {
            assert!(project_is_valid(good), "{good}");
        }
        for bad in ["", "Example", "1project", "a/b", "a?b", "project-"] {
            assert!(!project_is_valid(bad), "{bad}");
        }
    }

    #[test]
    fn the_body_loses_its_model_and_carries_the_vertex_version() {
        let messages =
            json!({"model": "example-model", "max_tokens": 10, "stream": true, "messages": []});
        let (model, body) = vertex_body(messages, DEFAULT_ANTHROPIC_VERSION);
        assert_eq!(model, "example-model");
        assert_eq!(
            body,
            json!({"anthropic_version": "vertex-2023-10-16", "max_tokens": 10, "stream": true, "messages": []})
        );
    }

    #[test]
    fn the_assertion_is_an_rs256_jwt_google_can_check() {
        let account = ServiceAccount::from_json(&key_file(DEFAULT_TOKEN_URI)).unwrap();
        let jwt = account.assertion(1_700_000_000).unwrap();
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(
            header,
            json!({"alg": "RS256", "typ": "JWT", "kid": "kid-1"})
        );
        let claims: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(
            claims,
            json!({
                "iss": "gateway@example-project.iam.gserviceaccount.com",
                "scope": "https://www.googleapis.com/auth/cloud-platform",
                "aud": "https://oauth2.googleapis.com/token",
                "iat": 1_700_000_000_u64,
                "exp": 1_700_003_600_u64,
            })
        );
        let public = ring::signature::UnparsedPublicKey::new(
            &ring::signature::RSA_PKCS1_2048_8192_SHA256,
            account.key.public().as_ref(),
        );
        public
            .verify(
                format!("{}.{}", parts[0], parts[1]).as_bytes(),
                &URL_SAFE_NO_PAD.decode(parts[2]).unwrap(),
            )
            .expect("the signature checks with the account's public key");
        // Debug names the account, never the key.
        let printed = format!("{account:?}");
        assert!(printed.contains("gateway@example-project"));
        assert!(!printed.contains("PRIVATE"));
    }

    #[test]
    fn a_file_that_is_not_a_service_account_key_is_refused_without_its_value() {
        let good: Value = serde_json::from_str(&key_file(DEFAULT_TOKEN_URI)).unwrap();
        let with = |key: &str, value: Value| {
            let mut file = good.clone();
            file[key] = value;
            ServiceAccount::from_json(&file.to_string()).unwrap_err()
        };
        assert!(ServiceAccount::from_json("not json").is_err());
        assert!(with("type", json!("authorized_user")).contains("type"));
        assert!(with("client_email", json!("")).contains("client_email"));
        assert!(
            with(
                "private_key",
                json!("-----BEGIN RSA PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----")
            )
            .contains("PKCS#8")
        );
        assert!(
            with(
                "private_key",
                json!("-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----")
            )
            .contains("RSA")
        );
        assert!(
            with("token_uri", json!("http://tokens.example.invalid/token")).contains("token_uri")
        );
        // A loopback http endpoint is a test's, and allowed.
        let mut local = good.clone();
        local["token_uri"] = json!("http://127.0.0.1:9/token");
        assert!(ServiceAccount::from_json(&local.to_string()).is_ok());
        let mut defaulted = good;
        defaulted.as_object_mut().unwrap().remove("token_uri");
        assert_eq!(
            ServiceAccount::from_json(&defaulted.to_string())
                .unwrap()
                .token_uri(),
            DEFAULT_TOKEN_URI
        );
    }

    #[test]
    fn a_token_is_fetched_again_five_minutes_before_it_expires() {
        let now = Instant::now();
        assert_eq!(
            refresh_at(now, Duration::from_secs(3600)),
            now + Duration::from_secs(3300)
        );
        // A lifetime shorter than twice the margin is used for half its length.
        assert_eq!(
            refresh_at(now, Duration::from_secs(120)),
            now + Duration::from_secs(60)
        );
    }

    #[derive(Default)]
    struct TokenStub {
        calls: AtomicUsize,
        expires_in: u64,
        refuse: bool,
    }

    async fn token_endpoint(
        State(stub): State<Arc<TokenStub>>,
        form: axum::extract::Form<std::collections::HashMap<String, String>>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse as _;
        let n = stub.calls.fetch_add(1, Ordering::SeqCst) + 1;
        assert_eq!(form["grant_type"], GRANT_TYPE);
        assert_eq!(form["assertion"].split('.').count(), 3);
        if stub.refuse {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                axum::Json(json!({"error": "invalid_grant"})),
            )
                .into_response();
        }
        axum::Json(json!({"access_token": format!("token-{n}"), "expires_in": stub.expires_in, "token_type": "Bearer"}))
            .into_response()
    }

    async fn source(stub: TokenStub) -> (TokenSource, Arc<TokenStub>) {
        let stub = Arc::new(stub);
        let app = axum::Router::new()
            .route("/token", post(token_endpoint))
            .with_state(Arc::clone(&stub));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let account =
            ServiceAccount::from_json(&key_file(&format!("http://{addr}/token"))).unwrap();
        (TokenSource::new(Arc::new(account)).unwrap(), stub)
    }

    #[tokio::test]
    async fn a_token_is_kept_until_it_nears_its_end_and_forgotten_on_request() {
        let (tokens, stub) = source(TokenStub {
            expires_in: 3600,
            ..TokenStub::default()
        })
        .await;
        assert_eq!(tokens.token().await.unwrap().expose(), "token-1");
        assert_eq!(tokens.token().await.unwrap().expose(), "token-1");
        assert_eq!(stub.calls.load(Ordering::SeqCst), 1);
        tokens.forget().await;
        assert_eq!(tokens.token().await.unwrap().expose(), "token-2");
        assert_eq!(stub.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_short_lived_token_is_fetched_again() {
        let (tokens, stub) = source(TokenStub {
            expires_in: 1,
            ..TokenStub::default()
        })
        .await;
        assert_eq!(tokens.token().await.unwrap().expose(), "token-1");
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(tokens.token().await.unwrap().expose(), "token-2");
        assert_eq!(stub.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_refused_assertion_fails_the_call_and_keeps_nothing() {
        let (tokens, stub) = source(TokenStub {
            refuse: true,
            ..TokenStub::default()
        })
        .await;
        assert_eq!(
            tokens.token().await.unwrap_err(),
            ProviderError::Unreachable
        );
        assert_eq!(
            tokens.token().await.unwrap_err(),
            ProviderError::Unreachable
        );
        assert_eq!(stub.calls.load(Ordering::SeqCst), 2);
    }
}

//! The read-only vault port and its OpenBao adapter.
//!
//! The gateway reads one version of one key by its id: `GET {mount}/data/{prefix}/{vaultId}/model-keys/{provider}?version=N`.
//! It never lists and never writes. The OpenBao role of the gateway may only `read` that path (`docs/own-keys.md`), so this is the
//! second line of the rule: the port has no method that does either, and a test of the adapter fails on any request that is
//! not that `GET` or the login.
//!
//! The login is the pod's Kubernetes login (the service-account token, read at each login) or, for a development OpenBao, a
//! token the caller holds. A token that OpenBao no longer accepts is replaced once. No error holds a URL, a path, a token or a
//! key: each failure is reduced to [`VaultError`].

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use super::provider::OwnProvider;
use super::secret::OwnKey;

/// Why a key could not be read. Carries nothing the request held.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum VaultError {
    /// The vault did not answer, or answered with an error.
    #[error("the vault is unavailable")]
    Unavailable,
    /// The vault has no such entry or version.
    #[error("the vault has no such key")]
    Missing,
}

/// The read-only port. No method lists, writes or deletes.
#[async_trait]
pub trait OwnKeyVault: Send + Sync {
    /// The key of `provider` at `version`, under the opaque `vault_id` of the person.
    ///
    /// # Errors
    /// [`VaultError`].
    async fn read(
        &self,
        vault_id: &str,
        provider: OwnProvider,
        version: u64,
    ) -> Result<OwnKey, VaultError>;
}

/// `true` for the opaque person id of the vault: 32 lower-case hex digits.
#[must_use]
pub fn is_vault_id(raw: &str) -> bool {
    raw.len() == 32 && raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// How the adapter gets a token.
#[derive(Clone)]
pub enum BaoAuth {
    /// The Kubernetes auth method: the service-account token in `token_file` logs in to `role`.
    Kubernetes {
        /// The role of the method this pod logs in as.
        role: String,
        /// The mount of the method (`kubernetes`).
        mount: String,
        /// The file the service-account token is read from.
        token_file: PathBuf,
    },
    /// A token the caller holds (a development OpenBao).
    Token(String),
}

impl std::fmt::Debug for BaoAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BaoAuth(<redacted>)")
    }
}

/// How to reach the KV v2 mount.
#[derive(Clone, Debug)]
pub struct OpenBaoSettings {
    /// OpenBao's address.
    pub address: String,
    /// The KV v2 mount (`secret`).
    pub mount: String,
    /// The path under the mount that the people's keys are under (`people`).
    pub path_prefix: String,
    /// The login.
    pub auth: BaoAuth,
    /// A PEM bundle the vault's certificate is also checked against.
    pub ca_pem: Option<Vec<u8>>,
    /// The timeout of each request.
    pub timeout: Duration,
    /// Allows `http://`. Never in a deployment.
    pub allow_insecure: bool,
}

/// Why the adapter could not be built.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BuildError {
    /// The address is not a usable `http(s)` URL.
    #[error("the vault address is not usable")]
    Address,
    /// The address is `http://` and the settings did not allow it.
    #[error("the vault address is not https")]
    Insecure,
    /// The mount, the prefix or the role is not a plain name.
    #[error("the vault mount, prefix or role is not a name")]
    Name,
    /// The CA bundle is not PEM.
    #[error("the vault CA is not PEM")]
    Ca,
    /// The HTTP client could not be made.
    #[error("the vault HTTP client could not be built")]
    Client,
}

/// A plain path name: segments of `A-Z a-z 0-9 - _ .`, none empty, `.` or `..`.
fn is_name(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 128
        && raw.split('/').all(|s| {
            !s.is_empty()
                && s != "."
                && s != ".."
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
}

/// The OpenBao adapter.
pub struct OpenBaoReader {
    http: reqwest::Client,
    base: String,
    mount: String,
    prefix: String,
    auth: BaoAuth,
    token: Mutex<Option<Zeroizing<String>>>,
}

impl std::fmt::Debug for OpenBaoReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OpenBaoReader")
    }
}

#[derive(Deserialize)]
struct Login {
    auth: LoginAuth,
}
#[derive(Deserialize)]
struct LoginAuth {
    client_token: String,
}
#[derive(Deserialize)]
struct Read {
    data: ReadData,
}
#[derive(Deserialize)]
struct ReadData {
    data: ReadKey,
}
#[derive(Deserialize)]
struct ReadKey {
    key: String,
}

/// The most an answer of the vault may weigh.
const MAX_BODY: usize = 256 * 1024;

impl OpenBaoReader {
    /// The adapter for `settings`.
    ///
    /// # Errors
    /// [`BuildError`].
    pub fn new(settings: OpenBaoSettings) -> Result<Self, BuildError> {
        let address = settings.address.trim().trim_end_matches('/').to_owned();
        let secure = address.starts_with("https://");
        if !secure && !address.starts_with("http://") {
            return Err(BuildError::Address);
        }
        let host = address.split_once("://").map_or("", |(_, rest)| rest);
        if host.is_empty() || host.contains(['@', '?', '#', ' ']) || host.contains("/") {
            return Err(BuildError::Address);
        }
        if !secure && !settings.allow_insecure {
            return Err(BuildError::Insecure);
        }
        if !is_name(&settings.mount) || !is_name(&settings.path_prefix) {
            return Err(BuildError::Name);
        }
        if let BaoAuth::Kubernetes { role, mount, .. } = &settings.auth
            && (!is_name(role) || !is_name(mount))
        {
            return Err(BuildError::Name);
        }
        let mut builder = reqwest::Client::builder()
            .timeout(settings.timeout)
            .connect_timeout(settings.timeout)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy();
        if let Some(pem) = &settings.ca_pem {
            let roots = reqwest::Certificate::from_pem_bundle(pem).map_err(|_| BuildError::Ca)?;
            if roots.is_empty() {
                return Err(BuildError::Ca);
            }
            for root in roots {
                builder = builder.add_root_certificate(root);
            }
        }
        let http = builder.build().map_err(|_| BuildError::Client)?;
        Ok(Self {
            http,
            base: address,
            mount: settings.mount,
            prefix: settings.path_prefix,
            auth: settings.auth,
            token: Mutex::new(None),
        })
    }

    async fn login(&self) -> Result<Zeroizing<String>, VaultError> {
        match &self.auth {
            BaoAuth::Token(token) => Ok(Zeroizing::new(token.clone())),
            BaoAuth::Kubernetes {
                role,
                mount,
                token_file,
            } => {
                let jwt = Zeroizing::new(
                    tokio::fs::read_to_string(token_file)
                        .await
                        .map_err(|_| VaultError::Unavailable)?,
                );
                let response = self
                    .http
                    .post(format!("{}/v1/auth/{mount}/login", self.base))
                    .json(&serde_json::json!({"role": role, "jwt": jwt.trim()}))
                    .send()
                    .await
                    .map_err(|_| VaultError::Unavailable)?;
                if !response.status().is_success() {
                    return Err(VaultError::Unavailable);
                }
                let body = bounded(response).await?;
                let login: Login =
                    serde_json::from_slice(&body).map_err(|_| VaultError::Unavailable)?;
                Ok(Zeroizing::new(login.auth.client_token))
            }
        }
    }

    async fn token(&self, fresh: bool) -> Result<Zeroizing<String>, VaultError> {
        let mut held = self.token.lock().await;
        if fresh || held.is_none() {
            *held = Some(self.login().await?);
        }
        held.as_ref()
            .map(|t| Zeroizing::new(t.to_string()))
            .ok_or(VaultError::Unavailable)
    }

    async fn get(&self, url: &str, token: &str) -> Result<reqwest::Response, VaultError> {
        self.http
            .get(url)
            .header("x-vault-token", token_header(token)?)
            .send()
            .await
            .map_err(|_| VaultError::Unavailable)
    }
}

/// The vault token as a header value that is marked sensitive: no debug output of a request prints it.
fn token_header(token: &str) -> Result<reqwest::header::HeaderValue, VaultError> {
    let mut value =
        reqwest::header::HeaderValue::from_str(token).map_err(|_| VaultError::Unavailable)?;
    value.set_sensitive(true);
    Ok(value)
}

async fn bounded(mut response: reqwest::Response) -> Result<Zeroizing<Vec<u8>>, VaultError> {
    let mut body = Zeroizing::new(Vec::new());
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| VaultError::Unavailable)?
    {
        if body.len() + chunk.len() > MAX_BODY {
            return Err(VaultError::Unavailable);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[async_trait]
impl OwnKeyVault for OpenBaoReader {
    async fn read(
        &self,
        vault_id: &str,
        provider: OwnProvider,
        version: u64,
    ) -> Result<OwnKey, VaultError> {
        if !is_vault_id(vault_id) || version == 0 {
            return Err(VaultError::Missing);
        }
        let url = format!(
            "{}/v1/{}/data/{}/{}/model-keys/{}?version={}",
            self.base,
            self.mount,
            self.prefix,
            vault_id,
            provider.id(),
            version
        );
        let mut response = self.get(&url, &self.token(false).await?).await?;
        // A token the vault no longer accepts is replaced once; then the verdict stands.
        if matches!(response.status().as_u16(), 403 | 401) {
            response = self.get(&url, &self.token(true).await?).await?;
        }
        match response.status().as_u16() {
            200 => {
                let body = bounded(response).await?;
                let read: Read =
                    serde_json::from_slice(&body).map_err(|_| VaultError::Unavailable)?;
                if read.data.data.key.is_empty() {
                    return Err(VaultError::Missing);
                }
                Ok(OwnKey::new(read.data.data.key))
            }
            404 => Err(VaultError::Missing),
            _ => Err(VaultError::Unavailable),
        }
    }
}

/// A vault that holds what a test put in it.
#[derive(Default)]
pub struct MemoryVault {
    keys: Mutex<std::collections::HashMap<(String, OwnProvider, u64), String>>,
    down: std::sync::atomic::AtomicBool,
    reads: std::sync::atomic::AtomicU64,
    delay_ms: std::sync::atomic::AtomicU64,
}

impl MemoryVault {
    /// An empty vault.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Put a key at a version.
    pub async fn put(&self, vault_id: &str, provider: OwnProvider, version: u64, key: &str) {
        self.keys
            .lock()
            .await
            .insert((vault_id.to_owned(), provider, version), key.to_owned());
    }

    /// Make every read fail as if the vault were down.
    pub fn set_down(&self, down: bool) {
        self.down.store(down, std::sync::atomic::Ordering::SeqCst);
    }

    /// Make every read take this long, as a slow vault does.
    pub fn set_delay(&self, delay: Duration) {
        self.delay_ms.store(
            u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::SeqCst,
        );
    }

    /// How many reads were made.
    #[must_use]
    pub fn reads(&self) -> u64 {
        self.reads.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait]
impl OwnKeyVault for MemoryVault {
    async fn read(
        &self,
        vault_id: &str,
        provider: OwnProvider,
        version: u64,
    ) -> Result<OwnKey, VaultError> {
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let delay = self.delay_ms.load(std::sync::atomic::Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        if self.down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(VaultError::Unavailable);
        }
        self.keys
            .lock()
            .await
            .get(&(vault_id.to_owned(), provider, version))
            .map(|k| OwnKey::new(k.clone()))
            .ok_or(VaultError::Missing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_header_is_sensitive() {
        let value = token_header("s.SECRET-TOKEN").unwrap();
        assert!(value.is_sensitive());
        assert!(!format!("{value:?}").contains("SECRET"));
        assert_eq!(
            token_header("bad\ntoken").err(),
            Some(VaultError::Unavailable)
        );
    }
}

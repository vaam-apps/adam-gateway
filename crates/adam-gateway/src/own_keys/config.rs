//! The `ownKeys` section of the file: off when absent.
//!
//! ```yaml
//! ownKeys:
//!   providers: [openai, anthropic]        # a subset of six; each has a fixed host in the code, never one in the file
//!   internal: { port: 3011 }              # the listener of the internal API (default 3011)
//!   vault:
//!     address: https://vault.example.invalid:8200
//!     auth: { kubernetes: { role: model-gateway } }   # or { token: { file: /secrets/dev-token } } on a developer's machine
//!   redis: { url: { file: /secrets/own-keys-redis/url } }
//! ```
//!
//! No key of this section is an address of a provider: a person's key can only go to the host of its provider in
//! [`OwnProvider::host`]. The internal API needs `identity.signedAgents`: it admits the orchestrator's workload signature.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use adam_service::config::file::{FileError, ProcessResolver, SecretRef, SecretString};
use schemars::JsonSchema;
use serde::Deserialize;

use super::provider::OwnProvider;
use super::vault::{BaoAuth, OpenBaoSettings};
use crate::config::{FileConfig, RedisMode};

/// The default port of the internal listener.
pub const DEFAULT_INTERNAL_PORT: u16 = 3011;
/// The least `ownKeys.maxMemoryBytes`.
pub const MIN_MEMORY_BYTES: u64 = 128 << 20;
/// The default path of the service-account token of a pod.
pub const DEFAULT_SA_TOKEN: &str = "/var/run/secrets/kubernetes.io/serviceaccount/token";

/// `ownKeys`.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct OwnKeysSection {
    /// The providers that are on: some of `openai`, `anthropic`, `openrouter`, `fireworks`, `together`, `mistral`. A closed
    /// list. DeepInfra is refused until its check can tell a key from none.
    pub providers: Vec<String>,
    /// The internal API's listener.
    #[serde(default)]
    pub internal: InternalSection,
    /// The vault the keys are read from.
    pub vault: VaultSection,
    /// The Redis the directory, the caps and the counters live in.
    pub redis: OwnKeysRedisSection,
    /// How long a key stays in memory, seconds (1 to 60, default 60).
    pub cache_secs: Option<u64>,
    /// The most that calls on own models may hold in memory at once on one replica, bytes (at least 128 MiB, default 512 MiB). A
    /// call that does not fit is `429 model_busy`.
    pub max_memory_bytes: Option<u64>,
}

/// `ownKeys.internal`.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct InternalSection {
    /// Default `0.0.0.0`.
    pub host: Option<String>,
    /// Default 3011.
    pub port: Option<u16>,
}

/// `ownKeys.vault`.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct VaultSection {
    /// OpenBao's address, `https://`.
    pub address: String,
    /// The KV v2 mount (default `secret`).
    pub mount: Option<String>,
    /// The path under the mount (default `people`).
    pub path_prefix: Option<String>,
    /// How the gateway logs in.
    pub auth: VaultAuthSection,
    /// A PEM file of the CA that signs the vault's certificate.
    pub ca_file: Option<PathBuf>,
    /// The timeout of each request, milliseconds (default 3000).
    pub timeout_ms: Option<u64>,
}

/// `ownKeys.vault.auth`: exactly one of the two.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct VaultAuthSection {
    /// The pod's Kubernetes login.
    pub kubernetes: Option<KubernetesAuthSection>,
    /// A token, from a mounted file: a development vault only.
    pub token: Option<SecretRef>,
}

/// `ownKeys.vault.auth.kubernetes`.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct KubernetesAuthSection {
    /// The role of the gateway's login.
    pub role: String,
    /// The mount of the Kubernetes method (default `kubernetes`).
    pub mount: Option<String>,
    /// The file the service-account token is read from.
    pub token_file: Option<PathBuf>,
}

/// `ownKeys.redis`: as `limits.redis`, with a prefix of its own.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct OwnKeysRedisSection {
    /// The connection URL: a mounted file.
    pub url: SecretRef,
    /// `single` (default) or `cluster`.
    #[serde(default)]
    pub mode: RedisMode,
    /// A PEM file of the CA that signs a `rediss://` server's certificate.
    pub ca_file: Option<PathBuf>,
    /// The prefix of every key (default `llm:`).
    pub key_prefix: Option<String>,
    /// The connection and answer timeout, milliseconds (default 150).
    pub timeout_ms: Option<u64>,
}

/// `ownKeys`, resolved.
#[derive(Clone, Debug)]
pub struct OwnKeysSettings {
    /// The providers that are on.
    pub providers: Vec<OwnProvider>,
    /// Where the internal API listens.
    pub internal: SocketAddr,
    /// The vault.
    pub vault: OpenBaoSettings,
    /// The Redis URL (holds a password).
    pub redis_url: SecretString,
    /// Whether it is a cluster.
    pub redis_cluster: bool,
    /// The CA of a `rediss://` server, read.
    pub redis_ca: Option<Vec<u8>>,
    /// The key prefix.
    pub redis_prefix: String,
    /// The Redis timeout.
    pub redis_timeout: Duration,
    /// How long a key stays in memory.
    pub cache_ttl: Duration,
    /// What the calls on own models may hold at once on this replica, bytes.
    pub max_memory_bytes: usize,
}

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

/// The rules of the section and of what it reserves.
pub(crate) fn rules(file: &FileConfig) -> Vec<FileError> {
    let mut errors = Vec::new();
    // The names are reserved whether the section is on or not, so turning it on never breaks a file that was valid.
    for (index, model) in file.models.iter().enumerate() {
        if model.id.starts_with("own.") {
            errors.push(FileError::rule(
                format!("models[{index}].id"),
                "ids that start with `own.` are a person's own models and are reserved",
            ));
        }
    }
    for (index, provider) in file.providers.iter().enumerate() {
        if provider.id.starts_with("own:") {
            errors.push(FileError::rule(
                format!("providers[{index}].id"),
                "ids that start with `own:` are reserved for a person's own keys",
            ));
        }
    }
    let Some(section) = &file.own_keys else {
        return errors;
    };
    let key = "ownKeys";
    let mut seen = BTreeSet::new();
    if section.providers.is_empty() {
        errors.push(FileError::rule(
            format!("{key}.providers"),
            "name at least one provider",
        ));
    }
    for (index, id) in section.providers.iter().enumerate() {
        if OwnProvider::parse(id).is_none() {
            errors.push(FileError::rule(
                format!("{key}.providers[{index}]"),
                "not one of openai, anthropic, openrouter, fireworks, together, mistral",
            ));
        } else if OwnProvider::parse(id).is_some_and(|p| !p.verifiable()) {
            errors.push(FileError::rule(
                format!("{key}.providers[{index}]"),
                "its model list answers a key that lacks the right scope as an anonymous caller, so a check cannot tell a key from none: it stays off (docs/own-keys.md)",
            ));
        } else if !seen.insert(id.as_str()) {
            errors.push(FileError::rule(
                format!("{key}.providers[{index}]"),
                "listed twice",
            ));
        }
    }
    if file.identity.signed_agents.is_none() {
        errors.push(FileError::rule(
            key,
            "the internal API admits the orchestrator's workload signature: turn on identity.signedAgents",
        ));
    }
    if section.internal.port == Some(0) {
        errors.push(FileError::rule(
            format!("{key}.internal.port"),
            "expected a whole number between 1 and 65535",
        ));
    }
    if section.internal.port.unwrap_or(DEFAULT_INTERNAL_PORT)
        == file.listen.port.unwrap_or(crate::config::DEFAULT_PORT)
    {
        errors.push(FileError::rule(
            format!("{key}.internal.port"),
            "the internal API listens on a port of its own: the edge must never reach it",
        ));
    }
    if section
        .max_memory_bytes
        .is_some_and(|b| b < MIN_MEMORY_BYTES)
    {
        errors.push(FileError::rule(
            format!("{key}.maxMemoryBytes"),
            "at least 134217728 (128 MiB): one unstreamed call with a full request holds about that much",
        ));
    }
    if section.cache_secs.is_some_and(|s| s == 0 || s > 60) {
        errors.push(FileError::rule(
            format!("{key}.cacheSecs"),
            "expected a whole number from 1 to 60: a key is never held longer than a minute",
        ));
    }
    let vault = &section.vault;
    if !vault.address.starts_with("https://") {
        errors.push(FileError::rule(
            format!("{key}.vault.address"),
            "expected an https:// address: a key travels on this connection",
        ));
    }
    for (name, value) in [
        ("mount", vault.mount.as_deref()),
        ("pathPrefix", vault.path_prefix.as_deref()),
    ] {
        if value.is_some_and(|v| !is_name(v)) {
            errors.push(FileError::rule(
                format!("{key}.vault.{name}"),
                "expected a plain name",
            ));
        }
    }
    match (&vault.auth.kubernetes, &vault.auth.token) {
        (Some(k), None) => {
            if !is_name(&k.role) || k.mount.as_deref().is_some_and(|m| !is_name(m)) {
                errors.push(FileError::rule(
                    format!("{key}.vault.auth.kubernetes"),
                    "the role and the mount are plain names",
                ));
            }
        }
        (None, Some(_)) => {}
        _ => errors.push(FileError::rule(
            format!("{key}.vault.auth"),
            "name exactly one of `kubernetes` and `token`",
        )),
    }
    errors
}

/// The settings of a file whose rules passed; the secrets are read and every error is reported together.
pub(crate) fn resolve(file: &FileConfig, errors: &mut Vec<FileError>) -> Option<OwnKeysSettings> {
    let section = file.own_keys.as_ref()?;
    let key = "ownKeys";
    let mut read = |at: String, reference: &SecretRef| match reference.resolve(&ProcessResolver) {
        Ok(value) => Some(value),
        Err(FileError::Secret { reason, .. }) => {
            errors.push(FileError::Secret { key: at, reason });
            None
        }
        Err(other) => {
            errors.push(other);
            None
        }
    };
    let redis_url = read(format!("{key}.redis.url"), &section.redis.url);
    let token = section
        .vault
        .auth
        .token
        .as_ref()
        .and_then(|reference| read(format!("{key}.vault.auth.token"), reference));
    let mut pem = |at: String, path: &Option<PathBuf>| -> Option<Option<Vec<u8>>> {
        match path {
            None => Some(None),
            Some(path) => match std::fs::read(path) {
                Ok(bytes) => Some(Some(bytes)),
                Err(_) => {
                    errors.push(FileError::rule(at, "cannot be read"));
                    None
                }
            },
        }
    };
    let redis_ca = pem(format!("{key}.redis.caFile"), &section.redis.ca_file);
    let vault_ca = pem(format!("{key}.vault.caFile"), &section.vault.ca_file);
    let auth = match (&section.vault.auth.kubernetes, token) {
        (Some(k), _) => BaoAuth::Kubernetes {
            role: k.role.clone(),
            mount: k.mount.clone().unwrap_or_else(|| "kubernetes".to_owned()),
            token_file: k
                .token_file
                .clone()
                .unwrap_or_else(|| PathBuf::from(DEFAULT_SA_TOKEN)),
        },
        (None, Some(token)) => BaoAuth::Token(token.expose().to_owned()),
        (None, None) => return None,
    };
    let host = section
        .internal
        .host
        .clone()
        .unwrap_or_else(|| "0.0.0.0".to_owned());
    let port = section.internal.port.unwrap_or(DEFAULT_INTERNAL_PORT);
    let Ok(internal) = format!("{host}:{port}").parse::<SocketAddr>() else {
        errors.push(FileError::rule(
            format!("{key}.internal.host"),
            "expected an IP address",
        ));
        return None;
    };
    Some(OwnKeysSettings {
        providers: section
            .providers
            .iter()
            .filter_map(|p| OwnProvider::parse(p))
            .collect(),
        internal,
        vault: OpenBaoSettings {
            address: section.vault.address.clone(),
            mount: section
                .vault
                .mount
                .clone()
                .unwrap_or_else(|| "secret".to_owned()),
            path_prefix: section
                .vault
                .path_prefix
                .clone()
                .unwrap_or_else(|| "people".to_owned()),
            auth,
            ca_pem: vault_ca?,
            timeout: Duration::from_millis(section.vault.timeout_ms.unwrap_or(3000)),
            allow_insecure: false,
        },
        redis_url: redis_url?,
        redis_cluster: section.redis.mode == RedisMode::Cluster,
        redis_ca: redis_ca?,
        redis_prefix: section
            .redis
            .key_prefix
            .clone()
            .unwrap_or_else(|| "llm:".to_owned()),
        redis_timeout: Duration::from_millis(section.redis.timeout_ms.unwrap_or(150)),
        cache_ttl: Duration::from_secs(section.cache_secs.unwrap_or(60)),
        max_memory_bytes: section
            .max_memory_bytes
            .map_or(crate::own_keys::call::DEFAULT_MEMORY_BYTES, |b| {
                usize::try_from(b).unwrap_or(usize::MAX)
            }),
    })
}

//! What every service does before it serves: read its command line, find its configuration and load
//! it (ADR-0053).
//!
//! A service takes `--config <path>` and `--check`. Given a file (explicitly, or at the fixed default
//! path `/etc/another/<service>/config.yaml` when that exists) it reads **only** the file, through
//! [`file::load`](super::file::load); a secret in it is `{ env: NAME }` or `{ file: PATH }` and is
//! resolved once at load. With neither, it reads the environment as it always did (the compatibility
//! window of ADR-0053, one release): the file and the environment are never merged.
//!
//! `HOST` and `PORT` stay what the platform says in both modes ([`listen_addr`](super::listen_addr)).
//!
//! The sections below are what the services' files share. A section is a typed, schema-checked
//! spelling of settings the services already had; each converts into the runtime type the service
//! uses (`AuthConfig`, [`ServiceSettings`], [`TelemetrySettings`]), so the code behind `main` is the
//! same in both modes.

use std::path::PathBuf;
use std::time::Duration;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::file::{
    CONFIG_EXIT, FileError, Loaded, ProcessResolver, Rules, SecretRef, SecretString, Secrets,
};
use super::{AuthConfig, ConfigError};
use crate::base_path::BasePath;

/// Where a service's file is when `--config` is not given.
#[must_use]
pub fn default_path(service: &str) -> PathBuf {
    PathBuf::from(format!("/etc/another/{service}/config.yaml"))
}

/// The command line every service takes. Anything it does not recognise is left in
/// [`Invocation::rest`], so a service's own subcommand (`another-staff migrate`) is still its own.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Invocation {
    /// `--config <path>`: the file to read, which must exist.
    pub config: Option<PathBuf>,
    /// `--check`: load, report and exit without connecting to anything.
    pub check: bool,
    /// Every other argument, in order.
    pub rest: Vec<String>,
}

impl Invocation {
    /// The process's own arguments (without the program name).
    ///
    /// # Errors
    /// When `--config` has no path or is given twice.
    pub fn from_env() -> Result<Self, String> {
        Self::parse(std::env::args().skip(1))
    }

    /// Parse `args`.
    ///
    /// # Errors
    /// When `--config` has no path or is given twice.
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut invocation = Self::default();
        let mut args = args.into_iter();
        while let Some(argument) = args.next() {
            let path = if argument == "--config" {
                Some(args.next().ok_or("--config needs a path")?)
            } else {
                argument.strip_prefix("--config=").map(str::to_owned)
            };
            match path {
                Some(path) => {
                    if path.is_empty() {
                        return Err("--config needs a path".to_owned());
                    }
                    if invocation.config.replace(PathBuf::from(path)).is_some() {
                        return Err("--config is given twice".to_owned());
                    }
                }
                None if argument == "--check" => invocation.check = true,
                None => invocation.rest.push(argument),
            }
        }
        Ok(invocation)
    }

    /// The file this run reads: the `--config` path, else the default path.
    #[must_use]
    pub fn path(&self, service: &str) -> PathBuf {
        self.config.clone().unwrap_or_else(|| default_path(service))
    }
}

/// Load a service's settings from its file, exiting [`CONFIG_EXIT`] with every error printed when
/// they are refused or there is no file.
///
/// `from_file` maps the loaded file into the service's runtime settings (it runs the rules that need
/// the resolved secrets, so it returns every error too). With `--check` the settings are only proven
/// and the process exits 0 here.
pub fn settings_or_exit<F, C>(
    service: &str,
    invocation: &Invocation,
    from_file: impl FnOnce(&Loaded<F>) -> Result<C, Vec<FileError>>,
) -> C
where
    F: DeserializeOwned + JsonSchema + Rules + Secrets,
{
    let path = invocation.path(service);
    let result = if invocation.config.is_none() && !path.exists() {
        Err(vec![FileError::Read {
            origin: path.display().to_string(),
            reason: format!(
                "there is no configuration file: pass --config <path>, or mount one at {} \
                 (the services read no environment variables for their settings)",
                path.display()
            ),
        }])
    } else {
        super::file::load::<F>(&path, &ProcessResolver).and_then(|loaded| from_file(&loaded))
    };
    match result {
        Ok(config) => {
            if invocation.check {
                println!(
                    "{service}: the configuration is valid (file {})",
                    path.display()
                );
                std::process::exit(0);
            }
            config
        }
        Err(errors) => {
            for error in &errors {
                eprintln!("{error}");
            }
            eprintln!(
                "{service}: {} configuration error(s) in {}; exiting {CONFIG_EXIT}",
                errors.len(),
                path.display()
            );
            std::process::exit(i32::from(CONFIG_EXIT));
        }
    }
}

/// Keep a parsed section, or record why it was refused under its `section` key.
///
/// A settings parser that already exists (`IdpSettings::from_lookup`) reports with an error type of
/// its own; this turns it into the file's [`FileError`] so every section's mistake is reported, not
/// only the first. The parsers' messages name what is wrong and never a value.
pub fn collect<T>(
    errors: &mut Vec<FileError>,
    section: &str,
    result: Result<T, impl ToString>,
) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            errors.push(FileError::rule(section, error.to_string()));
            None
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The sections the services' files share.
// ---------------------------------------------------------------------------------------------

/// `listen`: where the service binds. `HOST` and `PORT` of the platform still win.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ListenSection {
    /// The address to bind (default `0.0.0.0`).
    pub host: Option<String>,
    /// The port to bind (the service's own default when absent).
    pub port: Option<u16>,
    /// The path the business routes are served under (default `/`): `/commerce` serves `/rpc/...`
    /// at `/commerce/rpc/...` and nothing at `/rpc/...`. The probes and `/.well-known/api-catalog`
    /// stay at the root ([`BasePath`]).
    pub base_path: Option<String>,
}

impl ListenSection {
    /// The rules of this section, under `prefix` (`listen`): a port is 1 to 65535, a base path is
    /// [`BasePath`]'s.
    pub fn rules(&self, prefix: &str) -> Vec<FileError> {
        let mut errors = Vec::new();
        if self.port == Some(0) {
            errors.push(FileError::rule(
                format!("{prefix}.port"),
                "expected a whole number between 1 and 65535",
            ));
        }
        errors.extend(BasePath::rules(
            &format!("{prefix}.basePath"),
            self.base_path.as_deref(),
        ));
        errors
    }

    /// The base path. Run [`ListenSection::rules`] first; a refused value is `/` here.
    #[must_use]
    pub fn base_path(&self) -> BasePath {
        self.base_path
            .as_deref()
            .and_then(BasePath::parse)
            .unwrap_or_default()
    }
}

/// `database`: the connection and its pool.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct DatabaseSection {
    /// The connection URL, which holds the password: always a reference.
    pub url: SecretRef,
    /// The most connections the pool opens (default 5).
    pub max_connections: Option<u32>,
    /// Seconds a caller waits for a connection (default 30).
    pub acquire_timeout_secs: Option<u64>,
    /// Milliseconds a statement may run before Postgres cancels it (default: no limit).
    pub statement_timeout_ms: Option<u64>,
}

impl DatabaseSection {
    /// The rules of this section, under `prefix` (`database`).
    pub fn rules(&self, prefix: &str) -> Vec<FileError> {
        let mut errors = Vec::new();
        if self.max_connections == Some(0) {
            errors.push(FileError::rule(
                format!("{prefix}.maxConnections"),
                "expected at least 1",
            ));
        }
        if self.acquire_timeout_secs == Some(0) {
            errors.push(FileError::rule(
                format!("{prefix}.acquireTimeoutSecs"),
                "expected at least 1",
            ));
        }
        errors
    }
}

/// `auth`: how the service verifies a bearer token. Same settings as `{PREFIX}_AUTH_*`.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct AuthSection {
    /// Where the issuer publishes its signing keys.
    pub jwks_url: String,
    /// The `iss` every accepted token carries.
    pub issuer: String,
    /// The `aud` every accepted token names.
    pub audience: String,
    /// Seconds a fetched key set is trusted (default 600).
    pub jwks_ttl_secs: Option<u64>,
    /// The shortest gap between two fetches caused by an unknown `kid`, in seconds (default 30).
    pub jwks_min_refetch_secs: Option<u64>,
    /// Seconds a JWKS fetch may take (default 5).
    pub jwks_timeout_secs: Option<u64>,
    /// Accept a DPoP-bound token with no proof (the BFF's trust boundary; default `false`).
    #[serde(default)]
    pub trust_proofless_bound_tokens: bool,
}

impl AuthSection {
    /// The rules of this section, under `prefix` (`auth`).
    pub fn rules(&self, prefix: &str) -> Vec<FileError> {
        let mut errors = Vec::new();
        if !(self.jwks_url.starts_with("https://") || self.jwks_url.starts_with("http://")) {
            errors.push(FileError::rule(
                format!("{prefix}.jwksUrl"),
                "expected an http(s) URL",
            ));
        }
        for (key, value) in [("issuer", &self.issuer), ("audience", &self.audience)] {
            if value.trim().is_empty() {
                errors.push(FileError::rule(
                    format!("{prefix}.{key}"),
                    "must not be empty",
                ));
            }
        }
        for (key, value) in [
            ("jwksTtlSecs", self.jwks_ttl_secs),
            ("jwksMinRefetchSecs", self.jwks_min_refetch_secs),
            ("jwksTimeoutSecs", self.jwks_timeout_secs),
        ] {
            if value == Some(0) {
                errors.push(FileError::rule(
                    format!("{prefix}.{key}"),
                    "expected a whole number of seconds above zero",
                ));
            }
        }
        errors
    }

    /// The verifier's settings. Run [`AuthSection::rules`] first.
    #[must_use]
    pub fn into_config(&self) -> AuthConfig {
        let seconds =
            |value: Option<u64>, default: u64| Duration::from_secs(value.unwrap_or(default));
        AuthConfig {
            jwks_url: self.jwks_url.trim().to_owned(),
            issuer: self.issuer.trim().to_owned(),
            audience: self.audience.trim().to_owned(),
            jwks_ttl: seconds(self.jwks_ttl_secs, 600),
            jwks_min_refetch: seconds(self.jwks_min_refetch_secs, 30),
            jwks_timeout: seconds(self.jwks_timeout_secs, 5),
            trust_proofless_bound_tokens: self.trust_proofless_bound_tokens,
        }
    }
}

/// `telemetry`: logs, traces and metrics.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct TelemetrySection {
    /// `json` (default) or `text`.
    pub log_format: Option<LogFormat>,
    /// A `tracing` filter directive (default `info,tower_http=info`). The `RUST_LOG` environment variable, when set and not
    /// empty, takes precedence over it; an invalid one is reported on stderr and this value is used. Other libraries stay at
    /// INFO whatever either says.
    pub log_filter: Option<String>,
    /// The OTLP/HTTP collector for traces, logs and metrics; none when absent.
    pub otlp_endpoint: Option<String>,
}

/// How a log line is written.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    /// Human-readable lines.
    Text,
    /// One JSON object per line.
    Json,
}

/// The telemetry a service starts with.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TelemetrySettings {
    /// `text` for human-readable lines; anything else, and `None`, is JSON lines.
    pub log_format: Option<String>,
    /// A filter directive; `None` is the default.
    pub log_filter: Option<String>,
    /// The OTLP endpoint; `None` exports nothing.
    pub otlp_endpoint: Option<String>,
    /// Headers sent with every OTLP request (an `authorization` for a collector that wants one). The
    /// values are secrets read from files by the service and print as `<redacted>`.
    pub otlp_headers: Vec<(String, SecretString)>,
}

impl TelemetrySettings {
    /// From the file's section.
    #[must_use]
    pub fn from_section(section: &TelemetrySection) -> Self {
        Self {
            log_format: section.log_format.map(|format| match format {
                LogFormat::Text => "text".to_owned(),
                LogFormat::Json => "json".to_owned(),
            }),
            log_filter: section.log_filter.clone(),
            otlp_endpoint: section.otlp_endpoint.clone(),
            otlp_headers: Vec::new(),
        }
    }

    /// Install the subscriber.
    pub fn init(&self, service_name: &str) -> crate::telemetry::TelemetryGuard {
        let headers: Vec<(String, String)> = self
            .otlp_headers
            .iter()
            .map(|(name, value)| (name.clone(), value.expose().to_owned()))
            .collect();
        crate::telemetry::init_configured_with_headers(
            service_name,
            self.log_format.as_deref(),
            self.log_filter.as_deref(),
            self.otlp_endpoint.as_deref(),
            &headers,
        )
    }
}

/// What a service needs of its listener and its database, whichever way it was configured.
///
/// This replaces `cratestack_service::ServiceConfig`, which can only be built from the environment
/// and opens its pool with a fixed size and no statement timeout (ADR-0050 decision 6).
#[derive(Clone, Debug)]
pub struct ServiceSettings {
    /// The address to bind (before the platform's `HOST`).
    pub host: String,
    /// The port to bind (before the platform's `PORT`).
    pub port: u16,
    /// The path the business routes are served under (`listen.basePath`).
    pub base_path: BasePath,
    /// The connection URL. Printing it prints `<redacted>`.
    pub database_url: SecretString,
    /// The pool's size, acquire wait and statement limit.
    pub pool: PoolSettings,
    /// The Redis URL, when the service uses Redis. Printing it prints `<redacted>`.
    pub redis_url: Option<SecretString>,
}

/// The pool a service opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolSettings {
    /// The most connections.
    pub max_connections: u32,
    /// How long a caller waits for one.
    pub acquire_timeout: Duration,
    /// The statement limit; `None` is Postgres's own (none).
    pub statement_timeout: Option<Duration>,
}

impl Default for PoolSettings {
    fn default() -> Self {
        Self {
            max_connections: 5,
            acquire_timeout: Duration::from_secs(30),
            statement_timeout: None,
        }
    }
}

impl ServiceSettings {
    /// From the file's sections, with the database URL (and Redis URL) already resolved.
    #[must_use]
    pub fn from_sections(
        default_port: u16,
        listen: &ListenSection,
        database: &DatabaseSection,
        database_url: &SecretString,
        redis_url: Option<&SecretString>,
    ) -> Self {
        let defaults = PoolSettings::default();
        Self {
            host: listen.host.clone().unwrap_or_else(|| "0.0.0.0".to_owned()),
            port: listen.port.unwrap_or(default_port),
            base_path: listen.base_path(),
            database_url: database_url.clone(),
            pool: PoolSettings {
                max_connections: database.max_connections.unwrap_or(defaults.max_connections),
                acquire_timeout: database
                    .acquire_timeout_secs
                    .map_or(defaults.acquire_timeout, Duration::from_secs),
                statement_timeout: database.statement_timeout_ms.map(Duration::from_millis),
            },
            redis_url: redis_url.cloned(),
        }
    }

    /// The bind address, before the platform's `HOST` and `PORT` ([`super::listen_addr`]).
    ///
    /// # Errors
    /// When the host and port do not form a socket address.
    pub fn bind_addr(&self) -> Result<std::net::SocketAddr, ConfigError> {
        format!("{}:{}", self.host, self.port)
            .parse()
            .map_err(|_| ConfigError::Invalid {
                name: "listen".to_owned(),
                reason: "host and port do not form a socket address".to_owned(),
            })
    }

    /// The Redis URL, or an error naming `component` that needs it.
    ///
    /// # Errors
    /// When no Redis URL is configured.
    pub fn require_redis_url(&self, component: &str) -> Result<&str, ConfigError> {
        self.redis_url
            .as_ref()
            .map(SecretString::expose)
            .ok_or_else(|| ConfigError::Invalid {
                name: "redis".to_owned(),
                reason: format!("{component} requires a Redis URL"),
            })
    }
}

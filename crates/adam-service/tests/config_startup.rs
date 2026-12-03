//! What a service's `main` does before it serves (ADR-0053): the command line, which source it reads,
//! and the sections the services' files share.

use std::path::{Path, PathBuf};
use std::time::Duration;

use adam_service::config::file::{
    FileError, Rules, SecretRef, SecretResolver, SecretString, Secrets, load_str,
};
use adam_service::config::startup::{
    AuthSection, DatabaseSection, Invocation, ListenSection, ServiceSettings, TelemetrySection,
    TelemetrySettings, default_path,
};
use schemars::JsonSchema;
use serde::Deserialize;

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(ToString::to_string).collect()
}

#[test]
fn the_command_line_takes_config_and_check_and_leaves_the_rest() {
    let invocation =
        Invocation::parse(args(&["migrate", "--config", "/etc/x.yaml", "--check"])).unwrap();
    assert_eq!(invocation.config, Some(PathBuf::from("/etc/x.yaml")));
    assert!(invocation.check);
    assert_eq!(invocation.rest, ["migrate"]);

    let joined = Invocation::parse(args(&["--config=/etc/y.yaml"])).unwrap();
    assert_eq!(joined.config, Some(PathBuf::from("/etc/y.yaml")));
    assert!(!joined.check);
}

#[test]
fn a_config_flag_without_a_path_or_given_twice_is_refused() {
    assert!(Invocation::parse(args(&["--config"])).is_err());
    assert!(Invocation::parse(args(&["--config="])).is_err());
    assert!(Invocation::parse(args(&["--config", "a", "--config=b"])).is_err());
}

#[test]
fn the_file_is_the_config_path_or_the_default_path() {
    let explicit = Invocation::parse(args(&["--config", "/tmp/c.yaml"])).unwrap();
    assert_eq!(explicit.path("example-service"), Path::new("/tmp/c.yaml"));
    let none = Invocation::default();
    let default = default_path("example-service");
    assert_eq!(
        default,
        Path::new("/etc/another/example-service/config.yaml")
    );
    assert_eq!(none.path("example-service"), default);
}

// A file shaped as the services' are: the shared sections, with a secret under `database.url`.

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct TestFile {
    #[serde(default)]
    listen: ListenSection,
    database: DatabaseSection,
    auth: AuthSection,
    #[serde(default)]
    telemetry: TelemetrySection,
}

impl Secrets for TestFile {
    fn secrets(&self) -> Vec<(&'static str, &SecretRef)> {
        vec![("database.url", &self.database.url)]
    }
}

impl Rules for TestFile {
    fn rules(&self) -> Vec<FileError> {
        let mut errors = self.database.rules("database");
        errors.extend(self.auth.rules("auth"));
        errors.extend(self.listen.rules("listen"));
        errors
    }
}

struct Fixed;

impl SecretResolver for Fixed {
    fn resolve(&self, reference: &SecretRef) -> Result<SecretString, String> {
        match reference {
            SecretRef::Env(name) if name == "DB" => {
                Ok(SecretString::new("postgres://svc:pw@db/svc"))
            }
            other => Err(format!("{other} is not set")),
        }
    }
}

const FILE: &str = "\
listen:
  host: 127.0.0.1
  port: 9000
database:
  url: { env: DB }
  maxConnections: 12
  acquireTimeoutSecs: 7
  statementTimeoutMs: 2500
auth:
  jwksUrl: https://idp.example/jwks
  issuer: https://idp.example
  audience: svc
  jwksTtlSecs: 60
telemetry:
  logFormat: json
  logFilter: warn
  otlpEndpoint: http://collector:4318
";

#[test]
fn the_shared_sections_become_the_runtime_settings() {
    let loaded = load_str::<TestFile>("test.yaml", FILE, &Fixed).unwrap();
    let file = &loaded.config;

    let service = ServiceSettings::from_sections(
        8100,
        &file.listen,
        &file.database,
        loaded.secret("database.url").unwrap(),
        None,
    );
    assert_eq!((service.host.as_str(), service.port), ("127.0.0.1", 9000));
    assert_eq!(service.pool.max_connections, 12);
    assert_eq!(service.pool.acquire_timeout, Duration::from_secs(7));
    assert_eq!(
        service.pool.statement_timeout,
        Some(Duration::from_millis(2500))
    );
    assert_eq!(service.database_url.expose(), "postgres://svc:pw@db/svc");

    let auth = file.auth.into_config();
    assert_eq!(auth.audience, "svc");
    assert_eq!(auth.jwks_ttl, Duration::from_secs(60));
    assert_eq!(
        auth.jwks_min_refetch,
        Duration::from_secs(30),
        "the default"
    );
    assert!(!auth.trust_proofless_bound_tokens);

    let telemetry = TelemetrySettings::from_section(&file.telemetry);
    assert_eq!(telemetry.log_format.as_deref(), Some("json"));
    assert_eq!(telemetry.log_filter.as_deref(), Some("warn"));
}

#[test]
fn the_defaults_are_the_ones_the_environment_had() {
    let text = "\
database: { url: { env: DB } }
auth: { jwksUrl: 'http://idp/jwks', issuer: i, audience: a }
";
    let loaded = load_str::<TestFile>("test.yaml", text, &Fixed).unwrap();
    let service = ServiceSettings::from_sections(
        8300,
        &loaded.config.listen,
        &loaded.config.database,
        loaded.secret("database.url").unwrap(),
        None,
    );
    assert_eq!((service.host.as_str(), service.port), ("0.0.0.0", 8300));
    assert_eq!(service.pool.max_connections, 5);
    assert_eq!(service.pool.statement_timeout, None);
}

fn settings_with(url: &str, redis: Option<&str>) -> ServiceSettings {
    ServiceSettings::from_sections(
        8100,
        &ListenSection::default(),
        &DatabaseSection {
            url: SecretRef::Env("DB".to_owned()),
            max_connections: None,
            acquire_timeout_secs: None,
            statement_timeout_ms: None,
        },
        &SecretString::new(url),
        redis.map(SecretString::new).as_ref(),
    )
}

#[test]
fn a_service_settings_debug_never_prints_the_database_url() {
    let settings = settings_with("postgres://svc:pw@db/svc", Some("rediss://:pw@redis"));
    let printed = format!("{settings:?}");
    assert!(!printed.contains("pw@"), "{printed}");
    assert!(printed.contains("redacted"));
    assert_eq!(
        settings.require_redis_url("x").unwrap(),
        "rediss://:pw@redis"
    );
    assert!(
        settings_with("postgres://u:p@db/x", None)
            .require_redis_url("x")
            .is_err()
    );
}

#[test]
fn a_listen_port_is_a_port_not_zero_and_not_a_word() {
    let with = |port: &str| {
        let text = format!(
            "listen: {{ port: {port} }}\ndatabase: {{ url: {{ env: DB }} }}\nauth: {{ jwksUrl: 'http://idp/jwks', issuer: i, audience: a }}\n"
        );
        load_str::<TestFile>("test.yaml", &text, &Fixed)
    };
    assert_eq!(with("9000").unwrap().config.listen.port, Some(9000));
    for bad in ["0", "70000", "-1", "eighty", "'80'"] {
        let errors = with(bad).unwrap_err();
        let text = errors
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("listen"), "{bad}: {text}");
    }
}

#[test]
fn an_unknown_key_a_bad_pool_and_a_bad_auth_url_are_all_reported_at_once() {
    let text = "\
database: { url: { env: DB }, maxConnections: 0, surprise: 1 }
auth: { jwksUrl: 'ftp://idp', issuer: '', audience: a, jwksTtlSecs: 0 }
";
    let errors = load_str::<TestFile>("test.yaml", text, &Fixed).unwrap_err();
    let text = errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("unexpected key(s): surprise"), "{text}");

    // Shape errors stop the later passes; fix the shape and the rules speak, all together.
    let shaped = "\
database: { url: { env: DB }, maxConnections: 0 }
auth: { jwksUrl: 'ftp://idp', issuer: '', audience: a, jwksTtlSecs: 0 }
";
    let errors = load_str::<TestFile>("test.yaml", shaped, &Fixed).unwrap_err();
    let text = errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    for key in [
        "database.maxConnections",
        "auth.jwksUrl",
        "auth.issuer",
        "auth.jwksTtlSecs",
    ] {
        assert!(text.contains(key), "{key} missing from:\n{text}");
    }
}

#[test]
fn a_secret_that_is_missing_names_the_variable_and_never_a_value() {
    let text = "\
database: { url: { env: NOT_SET } }
auth: { jwksUrl: 'http://idp/jwks', issuer: i, audience: a }
";
    let errors = load_str::<TestFile>("test.yaml", text, &Fixed).unwrap_err();
    let text = errors[0].to_string();
    assert!(
        text.contains("database.url") && text.contains("NOT_SET"),
        "{text}"
    );
}

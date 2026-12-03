//! The YAML loader's four acceptance tests (ADR-0050), plus the two that make it usable: a valid file
//! loads and resolves its secrets, and a broken file reports every error at once.

use std::path::Path;

use adam_service::config::file::{
    FileError, ProcessResolver, Rules, SecretRef, SecretResolver, SecretString, Secrets, load,
    load_str,
};
use schemars::JsonSchema;
use serde::Deserialize;

// A configuration shaped like a service's: a secret under `service.database.url`, a nested object, a
// defaulted section and a rule that is not about the shape.

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct TestConfig {
    service: ServiceSection,
    #[serde(default)]
    telemetry: TelemetrySection,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ServiceSection {
    database: DatabaseSection,
    production: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DatabaseSection {
    url: SecretRef,
    pool_size: u32,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct TelemetrySection {
    otlp: Option<OtlpSection>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct OtlpSection {
    endpoint: String,
}

impl Secrets for TestConfig {
    fn secrets(&self) -> Vec<(&'static str, &SecretRef)> {
        vec![("service.database.url", &self.service.database.url)]
    }
}

impl Rules for TestConfig {
    fn rules(&self) -> Vec<FileError> {
        let mut errors = Vec::new();
        if self.service.database.pool_size == 0 {
            errors.push(FileError::rule(
                "service.database.poolSize",
                "expected a pool size above zero",
            ));
        }
        if self.service.production && self.telemetry.otlp.is_none() {
            errors.push(FileError::rule(
                "telemetry.otlp",
                "a production service must name an OTLP endpoint",
            ));
        }
        errors
    }
}

/// A resolver that answers from a fixed list, so a test never touches the environment or the disk.
struct Fixture(Vec<(&'static str, &'static str)>);

impl SecretResolver for Fixture {
    fn resolve(&self, reference: &SecretRef) -> Result<SecretString, String> {
        match reference {
            SecretRef::Env(env) => self
                .0
                .iter()
                .find(|(name, _)| name == env)
                .map(|(_, value)| SecretString::new(*value))
                .ok_or_else(|| format!("environment variable {env} is not set")),
            SecretRef::File(file) => Err(format!(
                "file {} cannot be read in this test",
                file.display()
            )),
        }
    }
}

const VALID: &str = "\
service:
  production: false
  database:
    url:
      env: DATABASE_URL
    poolSize: 8
telemetry:
  otlp:
    endpoint: http://collector:4317
";

fn fixture() -> Fixture {
    Fixture(vec![("DATABASE_URL", "postgres://ledger@db/ledger")])
}

fn text(errors: &[FileError]) -> String {
    errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_valid_file_loads_and_resolves_its_secret() {
    let loaded = load_str::<TestConfig>("config.yaml", VALID, &fixture())
        .expect("the file is valid and its secret resolves");
    assert_eq!(loaded.config.service.database.pool_size, 8);
    assert_eq!(
        loaded
            .config
            .telemetry
            .otlp
            .as_ref()
            .expect("the file names an OTLP endpoint")
            .endpoint,
        "http://collector:4317"
    );
    assert_eq!(
        loaded
            .secret("service.database.url")
            .expect("the secret is named")
            .expose(),
        "postgres://ledger@db/ledger"
    );
}

#[test]
fn an_unknown_key_at_the_top_level_is_refused_naming_it() {
    let source = format!("{VALID}surprise: 1\n");
    let errors = load_str::<TestConfig>("config.yaml", &source, &fixture())
        .expect_err("an unknown top-level key is refused");
    assert!(
        text(&errors).contains("surprise"),
        "the error names the key: {errors:?}"
    );
}

#[test]
fn an_unknown_key_nested_is_refused_naming_it() {
    let source = VALID.replace("    poolSize: 8\n", "    poolSize: 8\n    surprise: 1\n");
    let errors = load_str::<TestConfig>("config.yaml", &source, &fixture())
        .expect_err("an unknown nested key is refused");
    let message = text(&errors);
    assert!(message.contains("surprise"), "{message}");
    assert!(
        message.contains("service.database"),
        "the error names where it is: {message}"
    );
}

#[test]
fn a_plain_string_at_a_secret_key_is_refused() {
    const SENTINEL: &str = "SENTINEL-not-a-reference";
    let source = VALID.replace(
        "    url:\n      env: DATABASE_URL\n",
        &format!("    url: {SENTINEL}\n"),
    );
    let errors = load_str::<TestConfig>("config.yaml", &source, &fixture())
        .expect_err("a value where a reference belongs is refused");
    let message = text(&errors);
    assert!(message.contains("service.database.url"), "{message}");
    assert!(
        !message.contains(SENTINEL),
        "an error never prints the value: {message}"
    );
}

#[test]
fn an_unresolved_reference_names_the_key_and_the_variable_never_a_value() {
    let errors = load_str::<TestConfig>("config.yaml", VALID, &Fixture(Vec::new()))
        .expect_err("an unset variable is refused");
    assert!(
        errors
            .iter()
            .any(|error| matches!(error, FileError::Secret { .. })),
        "{errors:?}"
    );
    let message = text(&errors);
    assert!(message.contains("service.database.url"), "{message}");
    assert!(message.contains("DATABASE_URL"), "{message}");
}

#[test]
fn a_syntax_error_reports_line_and_column_only() {
    let errors = load_str::<TestConfig>("config.yaml", "service: [unclosed\n", &fixture())
        .expect_err("a broken document is refused");
    assert_eq!(errors.len(), 1, "syntax alone: {errors:?}");
    match &errors[0] {
        FileError::Syntax { line, column, .. } => {
            assert!(*line >= 1, "the line is reported: {errors:?}");
            assert!(*column >= 1, "the column is reported: {errors:?}");
        }
        other => panic!("expected a syntax error, got {other:?}"),
    }
}

#[test]
fn every_shape_error_is_reported_at_once() {
    // Two unknown keys, one at the root and one nested: a person fixing the file should see both
    // rather than re-run the loader once per mistake.
    let source = format!("{VALID}surprise: 1\n").replace(
        "    poolSize: 8\n",
        "    poolSize: 8\n    otherSurprise: 2\n",
    );
    let errors = load_str::<TestConfig>("config.yaml", &source, &fixture())
        .expect_err("the file is refused");
    let message = text(&errors);
    assert!(message.contains("surprise"), "{message}");
    assert!(message.contains("otherSurprise"), "{message}");
    assert!(errors.len() >= 2, "both at once: {errors:?}");
}

#[test]
fn a_rule_error_is_reported_once_the_shape_is_right() {
    let source = VALID.replace("poolSize: 8", "poolSize: 0");
    let errors = load_str::<TestConfig>("config.yaml", &source, &fixture())
        .expect_err("a pool of zero is refused");
    assert!(
        errors
            .iter()
            .any(|error| matches!(error, FileError::Rule { .. })),
        "{errors:?}"
    );
    assert!(
        text(&errors).contains("service.database.poolSize"),
        "{errors:?}"
    );
}

#[test]
fn a_missing_file_is_a_read_error_not_a_panic() {
    let errors = load::<TestConfig>(Path::new("/nonexistent/another/config.yaml"), &fixture())
        .expect_err("a missing file is refused");
    assert!(matches!(errors[0], FileError::Read { .. }), "{errors:?}");
}

#[test]
fn a_secret_never_prints_itself() {
    let secret = SecretString::new("hunter2");
    assert_eq!(format!("{secret:?}"), "SecretString(<redacted>)");
    assert_eq!(format!("{secret}"), "<redacted>");
    assert_eq!(secret.expose(), "hunter2");
}

#[test]
fn a_secret_file_loses_one_trailing_newline_only() {
    // A PEM key ends with a newline of its own; stripping every trailing newline would change the
    // bytes a signer is handed. One, not all.
    let path = std::env::temp_dir().join(format!("another-config-{}.secret", std::process::id()));
    std::fs::write(&path, "hunter2\n\n").expect("the fixture is written");
    let value = ProcessResolver
        .resolve(&SecretRef::File(path.clone()))
        .expect("the file is readable");
    assert_eq!(value.expose(), "hunter2\n");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_reference_prints_as_the_reference() {
    let environment = SecretRef::Env("DATABASE_URL".to_owned());
    assert_eq!(environment.to_string(), "env DATABASE_URL");
    assert!(!format!("{environment:?}").contains("postgres"));
}

// Secrets whose key is built at run time, one per entry of a list (the identity provider's signing keys,
// ADR-0059): resolved like the others, filed under their own key, and refused by that key.

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListConfig {
    keys: Vec<SecretRef>,
}

impl Secrets for ListConfig {
    fn secrets(&self) -> Vec<(&'static str, &SecretRef)> {
        Vec::new()
    }

    fn indexed_secrets(&self) -> Vec<(String, &SecretRef)> {
        self.keys
            .iter()
            .enumerate()
            .map(|(index, reference)| (format!("keys[{index}]"), reference))
            .collect()
    }
}

impl Rules for ListConfig {
    fn rules(&self) -> Vec<FileError> {
        Vec::new()
    }
}

#[test]
fn a_secret_named_by_position_is_resolved_and_found_by_its_key() {
    let loaded = load_str::<ListConfig>(
        "list.yaml",
        "keys: [{ env: ONE }, { env: TWO }]",
        &Fixed(&[("ONE", "1"), ("TWO", "2")]),
    )
    .unwrap();
    assert_eq!(
        loaded.secret("keys[1]").map(SecretString::expose),
        Some("2")
    );
    assert_eq!(loaded.secrets().len(), 2);
}

#[test]
fn a_secret_named_by_position_that_is_missing_is_refused_by_that_position() {
    let errors = load_str::<ListConfig>(
        "list.yaml",
        "keys: [{ env: ONE }, { env: TWO }]",
        &Fixed(&[("ONE", "1")]),
    )
    .unwrap_err();
    assert_eq!(errors.len(), 1);
    assert!(
        errors[0].to_string().starts_with("keys[1]: env TWO"),
        "{errors:?}"
    );
}

struct Fixed<'a>(&'a [(&'a str, &'a str)]);

impl SecretResolver for Fixed<'_> {
    fn resolve(&self, reference: &SecretRef) -> Result<SecretString, String> {
        match reference {
            SecretRef::Env(name) => self
                .0
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| SecretString::new(*value))
                .ok_or_else(|| format!("environment variable {name} is not set")),
            SecretRef::File(_) => Err("no files".to_owned()),
        }
    }
}

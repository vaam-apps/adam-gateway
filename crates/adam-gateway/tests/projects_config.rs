//! The `projects` section: off by default, and refused unless everything that makes a charge whole is there.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use adam_gateway::config::{Config, FileConfig};
use adam_service::config::file::{FileError, ProcessResolver, load_str};

const EXAMPLE: &str = include_str!("../config.example.yaml");
/// The example has `limits` commented out.
const LIMITS: &str = "limits:
  redis: { url: { file: DIR/limits-redis/url } }
";
const PROJECTS: &str = "projects:
  access: { url: \"http://orchestrator.example.invalid:8081\", token: { file: DIR/projects-token } }
";

/// The example with its secrets in `dir`, signed agents on, and `section` at the top level.
fn file(dir: &std::path::Path, section: &str) -> String {
    let at = dir.display().to_string();
    let signed = format!(
        "  clientHeader: x-edge-kind\n  signedAgents:\n    audience: gateway\n    seal: {{ publicKeysHex: [\"c22b2b6f3c0e2c4a44a3b6c9d3f2a1e0c22b2b6f3c0e2c4a44a3b6c9d3f2a1e0\"] }}\n    redis: {{ url: {{ file: {at}/edge-redis-url }} }}\n    prompt: {{ audience: \"https://api.example.invalid\" }}\n"
    );
    let text = EXAMPLE
        .replace("/secrets/", &format!("{at}/"))
        .replace("  clientHeader: x-edge-kind\n", &signed);
    let text = format!(
        "{text}\n{}",
        format!("{LIMITS}{section}").replace("DIR", &at)
    );
    // Every secret the file names, whatever it is: a Redis address reads as any of them.
    for path in text.split(|c: char| c.is_whitespace() || "{},\"".contains(c)) {
        if path.starts_with(&at) {
            std::fs::create_dir_all(std::path::Path::new(path).parent().unwrap()).unwrap();
            std::fs::write(path, "redis://127.0.0.1:6379/\n").unwrap();
        }
    }
    text
}

fn load(text: &str) -> Result<Config, Vec<FileError>> {
    load_str::<FileConfig>("test.yaml", text, &ProcessResolver)
        .and_then(|loaded| Config::from_file(&loaded))
}

fn errors_of(text: &str) -> String {
    load(text)
        .expect_err("refused")
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn it_is_off_when_absent_and_has_its_defaults_when_there() {
    let dir = tempfile::tempdir().unwrap();
    assert!(load(&file(dir.path(), "")).unwrap().projects.is_none());
    let on = load(&file(dir.path(), PROJECTS)).unwrap().projects.unwrap();
    assert_eq!(on.internal.port(), 3012);
    assert_eq!(on.max_in_flight, 8);
    assert_eq!(on.ledger_subject, "adam-gateway");
    assert_eq!(on.access_timeout.as_millis(), 1000);
    assert_eq!(on.access_url, "http://orchestrator.example.invalid:8081");
    assert!(!format!("{on:?}").contains("redis://"), "the token shows");
}

#[test]
fn it_needs_the_signature_the_ledger_the_debit_and_the_counter() {
    let dir = tempfile::tempdir().unwrap();
    let whole = file(dir.path(), PROJECTS);
    // Drop one block of the file: the line `key:` at its indentation, and what is under it.
    let without = |key: &str| {
        let mut dropping = None;
        let kept: Vec<&str> = whole
            .lines()
            .filter(|line| {
                let depth = line.len() - line.trim_start().len();
                if dropping.is_some_and(|at| depth <= at) && !line.trim().is_empty() {
                    dropping = None;
                }
                if line.trim_start().starts_with(key)
                    && line.trim_end() == line.trim_end().trim_start_matches('#')
                {
                    dropping = Some(depth);
                }
                dropping.is_none()
            })
            .collect();
        assert!(
            kept.len() < whole.lines().count(),
            "{key} is not in the file"
        );
        kept.join("\n")
    };
    for (key, says) in [
        ("signedAgents:", "identity.signedAgents"),
        ("debit:", "without budget.treasury.debit"),
        ("treasury:", "budget.treasury"),
        ("limits:", "the Redis of `limits`"),
    ] {
        let errors = errors_of(&without(key));
        assert!(errors.contains(says), "{key}: {errors}");
    }
}

#[test]
fn it_refuses_a_wrong_value_and_a_shared_port() {
    let dir = tempfile::tempdir().unwrap();
    for (more, at) in [
        ("  internal: { port: 0 }\n", "projects.internal.port"),
        ("  internal: { host: gateway }\n", "projects.internal.host"),
        ("  maxInFlight: 0\n", "projects.maxInFlight"),
        ("  maxInFlight: 1001\n", "projects.maxInFlight"),
        ("  ledgerSubject: \"a b\"\n", "projects.ledgerSubject"),
        ("  owner: someone\n", "projects"),
    ] {
        let errors = errors_of(&file(dir.path(), &format!("{PROJECTS}{more}")));
        assert!(errors.contains(at), "{more}: {errors}");
    }
    let public = load(&file(dir.path(), "")).unwrap().listen.port();
    let shared = format!("{PROJECTS}  internal: {{ port: {public} }}\n");
    assert!(errors_of(&file(dir.path(), &shared)).contains("projects.internal.port"));
    let ftp = PROJECTS.replace("http://", "ftp://");
    assert!(errors_of(&file(dir.path(), &ftp)).contains("projects.access.url"));
    let slow = PROJECTS.replace("access: {", "access: { timeoutMs: 10001,");
    assert!(errors_of(&file(dir.path(), &slow)).contains("projects.access.timeoutMs"));
}

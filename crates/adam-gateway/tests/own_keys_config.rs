//! The `ownKeys` section: off by default, a closed list of providers with no address in the file, an https vault, the
//! reserved names, and no secret in a message or a `Debug`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use adam_gateway::config::{Config, FileConfig};
use adam_service::config::file::{FileError, ProcessResolver, load_str};

const EXAMPLE: &str = include_str!("../config.example.yaml");

/// The example with every `/secrets/` path in `dir`, signed agents on, and `own` appended at the top level.
fn file(dir: &std::path::Path, own: &str) -> String {
    for sub in [
        "provider-deepinfra",
        "provider-llama",
        "provider-speech",
        "provider-tts",
        "otel",
        "provider-fireworks",
        "provider-mistral",
        "provider-gemini",
        "provider-anthropic",
        "files-s3",
        "own-redis",
    ] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
    }
    for (name, text) in [
        ("provider-deepinfra/apiKey", "k1\n"),
        ("provider-llama/apiKey", "k2\n"),
        ("provider-speech/apiKey", "k3\n"),
        ("provider-tts/apiKey", "k4\n"),
        ("provider-fireworks/apiKey", "k5\n"),
        ("provider-mistral/apiKey", "k6\n"),
        ("provider-gemini/apiKey", "k7\n"),
        ("provider-anthropic/apiKey", "k8\n"),
        ("files-s3/accessKeyId", "AKID\n"),
        ("files-s3/secretAccessKey", "secret\n"),
        ("otel/authorization", "Bearer t\n"),
        (
            "own-redis/url",
            "redis://user:REDIS-PASSWORD-PLANTED@127.0.0.1:6379/\n",
        ),
        ("edge-redis-url", "redis://127.0.0.1:6379/\n"),
        ("dev-token", "s.DEV-TOKEN-PLANTED\n"),
    ] {
        std::fs::write(dir.join(name), text).unwrap();
    }
    let signed = format!(
        "  signedAgents:\n    audience: gateway\n    seal: {{ publicKeysHex: [\"c22b2b6f3c0e2c4a44a3b6c9d3f2a1e0c22b2b6f3c0e2c4a44a3b6c9d3f2a1e0\"] }}\n    redis: {{ url: {{ file: {}/edge-redis-url }} }}\n    prompt: {{ audience: \"https://api.example.invalid\" }}\n",
        dir.display()
    );
    let text = EXAMPLE
        .replace("/secrets/", &format!("{}/", dir.display()))
        .replace(
            "  clientHeader: x-edge-kind\n",
            &format!("  clientHeader: x-edge-kind\n{signed}"),
        );
    format!("{text}\n{}", own.replace("DIR", &dir.display().to_string()))
}

const OWN: &str = "ownKeys:
  providers: [openai, anthropic]
  vault:
    address: https://bao.example.invalid:8200
    auth: { kubernetes: { role: gateway } }
  redis: { url: { file: DIR/own-redis/url } }
";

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
fn it_is_off_when_the_file_does_not_say_so() {
    let dir = tempfile::tempdir().unwrap();
    assert!(load(&file(dir.path(), "")).unwrap().own_keys.is_none());
}

#[test]
fn it_reads_its_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let config = load(&file(dir.path(), OWN)).unwrap();
    let own = config.own_keys.expect("ownKeys");
    assert_eq!(
        own.providers.iter().map(|p| p.id()).collect::<Vec<_>>(),
        ["openai", "anthropic"]
    );
    assert_eq!(own.internal.port(), 3011);
    assert_eq!(own.cache_ttl.as_secs(), 60);
    assert_eq!(own.vault.mount, "secret");
    assert_eq!(own.vault.path_prefix, "people");
    assert!(!own.vault.allow_insecure);
    assert_eq!(own.redis_prefix, "llm:");
    assert_eq!(own.max_memory_bytes, 512 << 20);
}

#[test]
fn it_refuses_what_could_send_a_key_somewhere_else_or_widen_the_list() {
    let dir = tempfile::tempdir().unwrap();
    let with = |own: &str| errors_of(&file(dir.path(), own));
    // A provider outside the closed list, a repeated one, none.
    assert!(
        with(&OWN.replace("[openai, anthropic]", "[openai, acme]"))
            .contains("ownKeys.providers[1]")
    );
    assert!(with(&OWN.replace("[openai, anthropic]", "[openai, openai]")).contains("listed twice"));
    assert!(with(&OWN.replace("[openai, anthropic]", "[]")).contains("at least one"));
    // No address of a provider can be written: the key is unknown.
    for field in [
        "baseUrl: https://evil.example",
        "host: evil.example",
        "hosts: { openai: https://evil.example }",
    ] {
        let text = OWN.replace(
            "providers: [openai, anthropic]",
            &format!("providers: [openai]\n  {field}"),
        );
        assert!(with(&text).contains("ownKeys"), "{field}");
    }
    let object_form = OWN.replace(
        "providers: [openai, anthropic]",
        "providers: [{ id: openai, baseUrl: \"https://evil.example\" }]",
    );
    assert!(load(&file(dir.path(), &object_form)).is_err());
    // A vault that is not https, a cache that outlives a minute, a port shared with the edge's listener, two logins.
    assert!(with(&OWN.replace("https://bao", "http://bao")).contains("https://"));
    assert!(with(&format!("{OWN}  cacheSecs: 61\n")).contains("cacheSecs"));
    assert!(with(&format!("{OWN}  cacheSecs: 0\n")).contains("cacheSecs"));
    assert!(with(&format!("{OWN}  maxMemoryBytes: 1048576\n")).contains("maxMemoryBytes"));
    assert!(with(&format!("{OWN}  internal: {{ port: 3010 }}\n")).contains("internal.port"));
    assert!(
        with(&OWN.replace(
            "auth: { kubernetes: { role: gateway } }",
            "auth: { kubernetes: { role: gateway }, token: { file: DIR/dev-token } }"
        ))
        .contains("exactly one")
    );
}

#[test]
fn it_needs_the_signed_agents_path_that_admits_the_orchestrator() {
    let dir = tempfile::tempdir().unwrap();
    // A file with no `identity.signedAgents` at all.
    let plain = EXAMPLE.replace("/secrets/", &format!("{}/", dir.path().display()));
    let without = format!(
        "{plain}\n{}",
        OWN.replace("DIR", &dir.path().display().to_string())
    );
    let errors = errors_of(&without);
    assert!(errors.contains("identity.signedAgents"), "{errors}");
}

#[test]
fn a_platform_model_or_provider_in_the_reserved_names_refuses_the_start() {
    let dir = tempfile::tempdir().unwrap();
    // Reserved whether the section is on or not.
    for own in ["", OWN] {
        let base = file(dir.path(), own);
        let model = base.replace("  - id: example-model\n", "  - id: own.openai.gpt-4.1\n");
        assert!(errors_of(&model).contains("own."), "{own:?}");
        let provider = base.replacen("  - id: deepinfra\n", "  - id: \"own:openai\"\n", 1);
        let errors = errors_of(&provider);
        assert!(errors.contains("own:"), "{errors}");
    }
}

#[test]
fn no_secret_is_in_a_debug_or_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let config = load(&file(dir.path(), OWN)).unwrap();
    let printed = format!("{config:?}");
    assert!(!printed.contains("REDIS-PASSWORD-PLANTED"), "{printed}");
    let dev = OWN.replace(
        "auth: { kubernetes: { role: gateway } }",
        "auth: { token: { file: DIR/dev-token } }",
    );
    let config = load(&file(dir.path(), &dev)).unwrap();
    let printed = format!("{config:?}");
    assert!(!printed.contains("DEV-TOKEN-PLANTED"), "{printed}");
    // A secret file that cannot be read names the key, not a value.
    std::fs::remove_file(dir.path().join("own-redis/url")).unwrap_or(());
    let errors = errors_of(&file(
        dir.path(),
        &OWN.replace("DIR/own-redis/url", "DIR/missing/url"),
    ));
    assert!(errors.contains("ownKeys.redis.url"), "{errors}");
    assert!(!errors.contains("PLANTED"), "{errors}");
}

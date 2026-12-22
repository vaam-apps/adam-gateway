//! The process stops when it cannot bind either of its ports: not only the internal one. Each case runs the real binary.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::{Duration, Instant};

const EXAMPLE: &str = include_str!("../config.example.yaml");

fn redis_url() -> String {
    std::env::var("ANOTHER_TEST_REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379/".into())
}

/// A free port: bound and let go.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The example with signed agents and own keys on, its secrets in `dir`, the internal API on `internal`.
fn config(dir: &std::path::Path, internal: u16) -> std::path::PathBuf {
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
        ("provider-deepinfra/apiKey", "k\n".to_owned()),
        ("provider-llama/apiKey", "k\n".to_owned()),
        ("provider-speech/apiKey", "k\n".to_owned()),
        ("provider-tts/apiKey", "k\n".to_owned()),
        ("provider-fireworks/apiKey", "k\n".to_owned()),
        ("provider-mistral/apiKey", "k\n".to_owned()),
        ("provider-gemini/apiKey", "k\n".to_owned()),
        ("provider-anthropic/apiKey", "k\n".to_owned()),
        ("files-s3/accessKeyId", "k\n".to_owned()),
        ("files-s3/secretAccessKey", "k\n".to_owned()),
        ("otel/authorization", "Bearer t\n".to_owned()),
        ("own-redis/url", format!("{}\n", redis_url())),
        ("edge-redis-url", format!("{}\n", redis_url())),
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
    let own = format!(
        "ownKeys:\n  providers: [openai]\n  internal: {{ host: 127.0.0.1, port: {internal} }}\n  vault:\n    address: https://vault.example.invalid:8200\n    auth: {{ kubernetes: {{ role: model-gateway }} }}\n  redis: {{ url: {{ file: {}/own-redis/url }}, keyPrefix: 'gwtest-start-{}:' }}\n",
        dir.display(),
        std::process::id()
    );
    let file = dir.join("config.yaml");
    std::fs::write(&file, format!("{text}\n{own}")).unwrap();
    file
}

/// Run the gateway with `public` as its port, and give back how it ended: its exit code, or `None` when it was still running
/// after the time allowed (it is then killed).
fn run(file: &std::path::Path, public: u16) -> Option<std::process::ExitStatus> {
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_adam-gateway"))
        .arg("--config")
        .arg(file)
        .env("HOST", "127.0.0.1")
        .env("PORT", public.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(25);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        if Instant::now() > until {
            child.kill().unwrap();
            child.wait().unwrap();
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn needs_redis() -> bool {
    let up = std::net::TcpStream::connect_timeout(
        &redis_url()
            .trim_start_matches("redis://")
            .split('/')
            .next()
            .unwrap()
            .rsplit('@')
            .next()
            .unwrap()
            .parse()
            .unwrap_or_else(|_| "127.0.0.1:6379".parse().unwrap()),
        Duration::from_millis(300),
    )
    .is_ok();
    if !up {
        assert!(
            std::env::var("ANOTHER_TEST_REQUIRE_REDIS").is_err(),
            "ANOTHER_TEST_REQUIRE_REDIS is set and Redis does not answer"
        );
        eprintln!("skipped: no Redis");
    }
    !up
}

/// The public port is taken: before, the internal API kept the process alive with only that port open.
#[test]
fn a_public_port_that_cannot_be_bound_ends_the_process() {
    if needs_redis() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let file = config(dir.path(), free_port());
    let status = run(&file, taken.local_addr().unwrap().port())
        .expect("the process ends when its public port cannot be bound");
    assert!(!status.success(), "{status:?}");
}

/// The internal port is taken: the start stops, with a failure code.
#[test]
fn an_internal_port_that_cannot_be_bound_ends_the_process() {
    if needs_redis() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let file = config(dir.path(), taken.local_addr().unwrap().port());
    let status =
        run(&file, free_port()).expect("the process ends when its internal port cannot be bound");
    assert!(!status.success(), "{status:?}");
}

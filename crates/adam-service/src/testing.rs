//! Test support (feature `testing`): a token issuer and a throwaway database.
//!
//! Nothing secret is committed: [`TestIssuer`] generates an Ed25519 key per instance and serves
//! its public half as a JWKS from an in-process HTTP server on an ephemeral port.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{Json, Router, routing::get};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair as _},
};
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use crate::config::AuthConfig;

/// The `iss` and `aud` every [`TestIssuer`] token carries by default.
pub const ISSUER: &str = "https://idp.test";
pub const AUDIENCE: &str = "another-test";
pub const KID: &str = "test-key-1";

/// An OpenID Provider's signing side: a key, a JWKS endpoint, a token minter.
pub struct TestIssuer {
    key_pair: Ed25519KeyPair,
    pkcs8: Vec<u8>,
    jwks_url: String,
    hits: Arc<AtomicUsize>,
    server: Option<JoinHandle<()>>,
}

impl TestIssuer {
    /// Generate a key and start serving its JWKS.
    pub async fn start() -> Self {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng)
            .expect("the system RNG generates an Ed25519 key")
            .as_ref()
            .to_vec();
        let key_pair = Ed25519KeyPair::from_pkcs8(&pkcs8).expect("a freshly generated key parses");
        let jwks = json!({ "keys": [{
            "kty": "OKP", "crv": "Ed25519", "use": "sig", "alg": "EdDSA", "kid": KID,
            "x": URL_SAFE_NO_PAD.encode(key_pair.public_key().as_ref()),
        }]});
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        let app = Router::new().route(
            "/.well-known/jwks.json",
            get(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                let body = jwks.clone();
                // `close`: a kept-alive connection would outlive `stop()` and keep answering.
                async move { ([(axum::http::header::CONNECTION, "close")], Json(body)) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("an ephemeral port is available");
        let jwks_url = format!(
            "http://{}/.well-known/jwks.json",
            listener.local_addr().expect("bound")
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            key_pair,
            pkcs8,
            jwks_url,
            hits,
            server: Some(server),
        }
    }

    /// The verifier config that trusts this issuer.
    #[must_use]
    pub fn config(&self) -> AuthConfig {
        AuthConfig {
            jwks_url: self.jwks_url.clone(),
            issuer: ISSUER.to_owned(),
            audience: AUDIENCE.to_owned(),
            jwks_ttl: Duration::from_secs(600),
            jwks_min_refetch: Duration::from_secs(30),
            jwks_timeout: Duration::from_secs(2),
            trust_proofless_bound_tokens: false,
        }
    }

    /// A config whose JWKS URL refuses connections (port 1).
    #[must_use]
    pub fn unreachable_config() -> AuthConfig {
        AuthConfig {
            jwks_url: "http://127.0.0.1:1/.well-known/jwks.json".to_owned(),
            ..Self::start_less_config()
        }
    }

    fn start_less_config() -> AuthConfig {
        AuthConfig {
            jwks_url: String::new(),
            issuer: ISSUER.to_owned(),
            audience: AUDIENCE.to_owned(),
            jwks_ttl: Duration::from_secs(600),
            jwks_min_refetch: Duration::from_secs(30),
            jwks_timeout: Duration::from_secs(2),
            trust_proofless_bound_tokens: false,
        }
    }

    /// How many times the JWKS endpoint has been fetched.
    #[must_use]
    pub fn jwks_fetches(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    /// Stop serving the JWKS; later fetches are refused.
    pub fn stop(&mut self) {
        if let Some(server) = self.server.take() {
            server.abort();
        }
    }

    /// The claims of a good token for `sub`: right issuer and audience, one hour left.
    #[must_use]
    pub fn claims(sub: &str) -> Value {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the clock is after 1970")
            .as_secs();
        json!({ "sub": sub, "iss": ISSUER, "aud": [AUDIENCE, "another-bff"], "iat": now, "exp": now + 3600 })
    }

    /// A good token for `sub`.
    #[must_use]
    pub fn token(&self, sub: &str) -> String {
        self.sign(&Self::claims(sub))
    }

    /// Sign arbitrary claims with this issuer's key (`kid` = [`KID`], `alg` = EdDSA).
    #[must_use]
    pub fn sign(&self, claims: &Value) -> String {
        self.sign_with_kid(claims, KID)
    }

    /// Sign under a different `kid`.
    #[must_use]
    pub fn sign_with_kid(&self, claims: &Value, kid: &str) -> String {
        let mut header = Header::new(Algorithm::EdDSA);
        header.kid = Some(kid.to_owned());
        jsonwebtoken::encode(&header, claims, &EncodingKey::from_ed_der(&self.pkcs8))
            .expect("claims serialise and the key signs")
    }

    /// The public key bytes (for forging an `HS256` token keyed with them).
    #[must_use]
    pub fn public_key(&self) -> Vec<u8> {
        self.key_pair.public_key().as_ref().to_vec()
    }
}

impl Drop for TestIssuer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// An Ed25519 key in the shape Authkestra and `jsonwebtoken` read: PKCS#8 v1, as DER and as PEM.
pub struct TestKey {
    pub der: Vec<u8>,
    pub pem: String,
    pub public: Vec<u8>,
}

impl TestKey {
    #[must_use]
    pub fn generate() -> Self {
        use ring::rand::SecureRandom as _;
        let mut seed = [0_u8; 32];
        SystemRandom::new()
            .fill(&mut seed)
            .expect("the system RNG fills 32 bytes");
        // RFC 8410 PrivateKeyInfo for id-Ed25519: this prefix, then the 32-byte seed.
        let mut der = vec![
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        der.extend_from_slice(&seed);
        let public = Ed25519KeyPair::from_seed_unchecked(&seed)
            .expect("any 32 bytes are a seed")
            .public_key()
            .as_ref()
            .to_vec();
        let body = base64::engine::general_purpose::STANDARD.encode(&der);
        let wrapped = body
            .as_bytes()
            .chunks(64)
            .map(|line| std::str::from_utf8(line).expect("base64 is ASCII"))
            .collect::<Vec<_>>()
            .join("\n");
        let pem = format!("-----BEGIN PRIVATE KEY-----\n{wrapped}\n-----END PRIVATE KEY-----\n");
        Self { der, pem, public }
    }

    /// The public half as a JWK (`kty` OKP, `crv` Ed25519) with the given `kid`.
    #[must_use]
    pub fn jwk(&self, kid: &str) -> Value {
        json!({ "kty": "OKP", "crv": "Ed25519", "use": "sig", "alg": "EdDSA", "kid": kid,
                "x": URL_SAFE_NO_PAD.encode(&self.public) })
    }

    /// Sign `claims` as `EdDSA` under `kid`.
    #[must_use]
    pub fn sign(&self, claims: &Value, kid: &str) -> String {
        let mut header = Header::new(Algorithm::EdDSA);
        header.kid = Some(kid.to_owned());
        jsonwebtoken::encode(&header, claims, &EncodingKey::from_ed_der(&self.der))
            .expect("claims serialise and the key signs")
    }
}

/// What a test process wrote to its logs and traces, for the redaction tests.
///
/// [`capture_telemetry`] installs one process-wide subscriber (so the tasks a service spawns are
/// captured too, on whatever thread they run): JSON logs into a buffer, and spans through the
/// OpenTelemetry layer into an in-memory exporter, the same two paths production has. It records
/// far more than production does by default, our own crates at TRACE and every dependency at
/// DEBUG, behind production's own [`crate::telemetry::redaction_filter`], because the question is
/// what *could* reach a log store if someone turned the level up.
pub struct Telemetry {
    logs: tokio::sync::Mutex<Logs>,
    spans: opentelemetry_sdk::trace::InMemorySpanExporter,
    provider: opentelemetry_sdk::trace::SdkTracerProvider,
}

const CAPTURE_FILTER: &str = "debug,adam_service=trace,another_idp=trace,\
                              another_bff=trace,commerce=trace,tower_http=trace";

/// What the log writer sent, and what has been read out of it so far. The writer is synchronous (`io::Write` inside
/// the subscriber), so it sends on an unbounded channel, whose `send` never waits; [`Telemetry::logs`] drains the
/// channel under an async lock.
struct Logs {
    sent: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    read: Vec<u8>,
}

#[derive(Clone)]
struct Buffer(tokio::sync::mpsc::UnboundedSender<Vec<u8>>);

impl std::io::Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        // A closed channel means the capture is gone: nothing is left to read the line.
        let _ = self.0.send(bytes.to_vec());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Starts capturing (once per process) and returns the capture.
///
/// # Panics
/// If another global subscriber was installed first: the capture would then see nothing, and a
/// redaction test that sees nothing passes for the wrong reason.
pub async fn capture_telemetry() -> &'static Telemetry {
    use opentelemetry::trace::TracerProvider as _;
    use tracing_subscriber::{EnvFilter, Registry, layer::SubscriberExt as _};

    static TELEMETRY: tokio::sync::OnceCell<Telemetry> = tokio::sync::OnceCell::const_new();
    TELEMETRY
        .get_or_init(|| async {
            let (sender, sent) = tokio::sync::mpsc::unbounded_channel();
            let spans = opentelemetry_sdk::trace::InMemorySpanExporter::default();
            let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
                .with_simple_exporter(spans.clone())
                .build();
            let writer = Buffer(sender);
            // Production's own rule first (`telemetry::init` installs the same filter): the test asks
            // what that pipeline records at the most verbose level anyone could set.
            let subscriber = Registry::default()
                .with(crate::telemetry::redaction_filter())
                .with(EnvFilter::new(CAPTURE_FILTER))
                .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("redaction-test")))
                .with(
                    tracing_subscriber::fmt::layer()
                        .json()
                        .with_ansi(false)
                        .with_current_span(true)
                        .with_span_list(true)
                        .with_writer(move || writer.clone()),
                );
            tracing::subscriber::set_global_default(subscriber)
                .expect("no other global subscriber is installed in a redaction test");
            opentelemetry::global::set_text_map_propagator(
                opentelemetry_sdk::propagation::TraceContextPropagator::new(),
            );
            Telemetry {
                logs: tokio::sync::Mutex::new(Logs {
                    sent,
                    read: Vec::new(),
                }),
                spans,
                provider,
            }
        })
        .await
}

impl Telemetry {
    /// Every log line so far, JSON, one per line.
    #[must_use]
    pub async fn logs(&self) -> String {
        let mut logs = self.logs.lock().await;
        while let Ok(bytes) = logs.sent.try_recv() {
            logs.read.extend_from_slice(&bytes);
        }
        String::from_utf8_lossy(&logs.read).into_owned()
    }

    /// Every span exported so far (closed spans, with their attributes and events), as text.
    #[must_use]
    pub fn spans(&self) -> String {
        let _ = self.provider.force_flush();
        format!("{:#?}", self.spans.get_finished_spans().unwrap_or_default())
    }

    /// How many spans were exported so far: a redaction test that exported none checked nothing.
    #[must_use]
    pub fn span_count(&self) -> usize {
        let _ = self.provider.force_flush();
        self.spans
            .get_finished_spans()
            .map_or(0, |spans| spans.len())
    }

    /// Panics if any of `secrets` appears in a log line or an exported span, naming where.
    ///
    /// # Panics
    /// When a secret was recorded.
    pub async fn assert_never_recorded(&self, secrets: &[&str]) {
        let logs = self.logs().await;
        let spans = self.spans();
        for secret in secrets {
            assert!(!secret.is_empty(), "an empty secret matches everything");
            if let Some(line) = logs.lines().find(|line| line.contains(secret)) {
                panic!("a log line carries {secret:?}:\n{line}");
            }
            if let Some(at) = spans.find(secret) {
                let start = at.saturating_sub(600);
                let end = (at + secret.len() + 200).min(spans.len());
                panic!(
                    "an exported span carries {secret:?}:\n...{}...",
                    spans.get(start..end).unwrap_or_default()
                );
            }
        }
    }

    /// Panics if the one-time `code` (digits) appears as a number of its own in a log line or span.
    ///
    /// A six-digit code is short enough to occur inside other numbers by chance (a timestamp's
    /// microseconds, a port), so this ignores each line's `timestamp` and matches only where the
    /// code is not part of a longer run of digits.
    ///
    /// # Panics
    /// When the code was recorded.
    pub async fn assert_code_never_recorded(&self, code: &str) {
        assert!(
            !code.is_empty() && code.bytes().all(|byte| byte.is_ascii_digit()),
            "a code is digits"
        );
        let standalone = |text: &str| {
            text.match_indices(code).any(|(at, _)| {
                let before = text[..at].bytes().next_back();
                let after = text[at + code.len()..].bytes().next();
                !before.is_some_and(|byte| byte.is_ascii_digit())
                    && !after.is_some_and(|byte| byte.is_ascii_digit())
            })
        };
        let logs = self.logs().await;
        for line in logs.lines() {
            let without_time = match serde_json::from_str::<Value>(line) {
                Ok(Value::Object(mut record)) => {
                    record.remove("timestamp");
                    Value::Object(record).to_string()
                }
                _ => line.to_owned(),
            };
            assert!(
                !standalone(&without_time),
                "a log line carries the code {code}:\n{line}"
            );
        }
        let spans = self.spans();
        assert!(
            !standalone(&spans),
            "an exported span carries the code {code}"
        );
    }

    /// Panics if a log line or span of ours carries a field that is not on
    /// [`crate::telemetry::ALLOWED_FIELDS`].
    ///
    /// # Panics
    /// When one does.
    pub async fn assert_fields_allowed(&self) {
        let logs = self.logs().await;
        for line in logs.lines() {
            let Ok(record) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let target = record.get("target").and_then(Value::as_str).unwrap_or("");
            if !crate::telemetry::OUR_TARGETS
                .iter()
                .any(|ours| target == *ours || target.starts_with(&format!("{ours}::")))
            {
                continue;
            }
            let mut names: Vec<String> = Vec::new();
            if let Some(fields) = record.get("fields").and_then(Value::as_object) {
                names.extend(fields.keys().filter(|key| *key != "message").cloned());
            }
            // The JSON names no span's target, so only our own request span is checked here; a
            // dependency's span (cratestack's, sqlx's) is not ours to allow-list. `tests/fields.rs`
            // checks every span this workspace opens, statically.
            let spans = record
                .get("spans")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for span in spans.iter().chain(record.get("span")) {
                if let Some(fields) = span.as_object()
                    && fields.get("name").and_then(Value::as_str) == Some("request")
                {
                    names.extend(fields.keys().filter(|key| *key != "name").cloned());
                }
            }
            for name in names {
                assert!(
                    crate::telemetry::is_allowed_field(&name),
                    "field `{name}` is not on telemetry::ALLOWED_FIELDS:\n{line}"
                );
            }
        }
    }
}

//! The S3 adapter of the `FileSource` port (ADR-AG-0009) against a stub S3: an in-process HTTP server that checks the
//! SigV4 header and answers `GetObject` for the keys it holds. It runs the port's conformance macro, then the cases the
//! adapter adds: whose prefix a request went under, gzip left as stored, the size limit before the body, a forged object.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use adam_gateway::file_source::{FileSource, FileSourceError};
use adam_gateway::file_source_s3::{
    DEFAULT_PREFIX, FileId, S3FileSource, account_segment, object_key,
};
use adam_gateway::s3::{S3Client, S3Settings};
use adam_gateway::testkit::caller;
use adam_service::config::file::SecretString;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use sha2::{Digest as _, Sha256};
use tokio::sync::Mutex;

const THREAD: &str = "0b9d7c1e-4f2a-4c8e-9a53-6e1f0d2b7a44";
const BUCKET: &str = "person-files";

/// Key (without the bucket) to (content type, bytes). Fixed when the stub starts.
type Objects = BTreeMap<String, (String, Vec<u8>)>;

#[derive(Clone, Default)]
struct Stub {
    objects: Arc<Objects>,
    /// The path of each request, bucket included, and whether it was signed.
    seen: Arc<Mutex<Vec<(String, bool)>>>,
}

async fn handle(State(stub): State<Stub>, request: Request) -> Response {
    let signed = request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/"));
    let path = request.uri().path().to_owned();
    stub.seen.lock().await.push((path.clone(), signed));
    if !signed || request.method() != "GET" {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(key) = path.strip_prefix(&format!("/{BUCKET}/")) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match stub.objects.get(key) {
        // A gzip object is sent with `Content-Encoding`, as a store that kept the upload's headers would.
        Some((content_type, bytes)) => {
            let mut response = (StatusCode::OK, bytes.clone()).into_response();
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, content_type.parse().unwrap());
            if bytes.starts_with(&[0x1f, 0x8b]) {
                response
                    .headers_mut()
                    .insert(header::CONTENT_ENCODING, "gzip".parse().unwrap());
            }
            response
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// A stub on its own thread and runtime, so a source can be made in a plain expression.
fn start(objects: Objects) -> (String, Stub) {
    let stub = Stub {
        objects: Arc::new(objects),
        seen: Arc::default(),
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let state = stub.clone();
    let app = Router::new().fallback(any(handle)).with_state(state);
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                axum::serve(listener, app).await.unwrap();
            });
    });
    (url, stub)
}

fn client(url: String) -> S3Client {
    S3Client::new(S3Settings {
        endpoint: url,
        region: "us-east-1".into(),
        bucket: BUCKET.into(),
        path_style: true,
        access_key_id: SecretString::new("AKIDEXAMPLE"),
        secret_access_key: SecretString::new("secret-never-logged"),
        timeout: Duration::from_secs(5),
    })
    .unwrap()
}

fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn id_of(bytes: &[u8]) -> String {
    format!("file-{THREAD}-{}", sha(bytes))
}

/// The key of `bytes` for `account`.
fn key_of(account: &str, bytes: &[u8]) -> String {
    object_key(
        DEFAULT_PREFIX,
        account,
        &FileId::parse(&id_of(bytes)).unwrap(),
    )
}

/// A stub holding `files` (account, content type, bytes), and the source over it.
fn world(files: &[(&str, &str, &[u8])]) -> (S3FileSource, Stub) {
    let mut objects = Objects::new();
    for (account, content_type, bytes) in files {
        objects.insert(
            key_of(account, bytes),
            ((*content_type).to_owned(), bytes.to_vec()),
        );
    }
    let (url, stub) = start(objects);
    (S3FileSource::new(client(url), DEFAULT_PREFIX), stub)
}

fn source() -> S3FileSource {
    world(&[("acct-a", "text/plain", b"hello")]).0
}

adam_gateway::file_source_conformance!(
    s3_file_source_conforms,
    source = source(),
    owner = "acct-a",
    id = &id_of(b"hello"),
    other = "acct-b",
    missing = &id_of(b"never uploaded"),
    bytes = b"hello",
);

#[tokio::test]
async fn the_stored_media_type_comes_with_the_bytes() {
    let (source, _) = world(&[("acct-a", "text/markdown", b"# hi")]);
    let got = source
        .fetch(&caller("acct-a"), &id_of(b"# hi"), 1 << 20)
        .await
        .unwrap();
    assert_eq!(got.media_type, "text/markdown");
    assert_eq!(&got.bytes[..], b"# hi");
}

#[tokio::test]
async fn account_b_asking_for_account_as_id_went_under_bs_prefix() {
    let (source, stub) = world(&[("acct-a", "text/plain", b"secret of a")]);
    let id = id_of(b"secret of a");
    let got = source.fetch(&caller("acct-b"), &id, 1 << 20).await;
    assert_eq!(got, Err(FileSourceError::NotFound));
    let seen = stub.seen.lock().await.clone();
    assert_eq!(seen.len(), 1);
    let (path, signed) = &seen[0];
    assert!(signed);
    assert!(path.contains(&account_segment("acct-b")), "{path}");
    assert!(!path.contains(&account_segment("acct-a")), "{path}");
    assert_eq!(
        path,
        &format!("/{BUCKET}/{}", key_of("acct-b", b"secret of a"))
    );
}

#[tokio::test]
async fn a_malformed_id_is_not_found_and_asks_the_store_nothing() {
    let (source, stub) = world(&[("acct-a", "text/plain", b"x")]);
    for bad in [
        "",
        "file-1",
        "../../etc/passwd",
        &id_of(b"x").to_uppercase(),
    ] {
        assert_eq!(
            source.fetch(&caller("acct-a"), bad, 1 << 20).await,
            Err(FileSourceError::NotFound),
            "{bad}"
        );
    }
    assert!(stub.seen.lock().await.is_empty());
}

#[tokio::test]
async fn a_gzip_file_comes_back_as_stored() {
    use std::io::Write as _;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(b"not undone").unwrap();
    let gz = encoder.finish().unwrap();
    let (source, _) = world(&[("acct-a", "application/gzip", &gz)]);
    let got = source
        .fetch(&caller("acct-a"), &id_of(&gz), 1 << 20)
        .await
        .unwrap();
    assert_eq!(&got.bytes[..], &gz[..]);
}

#[tokio::test]
async fn an_object_over_the_limit_is_too_large_and_the_hard_cap_is_ten_mib() {
    let big = vec![b'a'; 10 * 1024 * 1024 + 1];
    let (source, _) = world(&[("acct-a", "text/plain", &big)]);
    // Whatever the caller allows, the adapter holds at most 10 MiB.
    assert_eq!(
        source
            .fetch(&caller("acct-a"), &id_of(&big), usize::MAX)
            .await,
        Err(FileSourceError::TooLarge)
    );
    let exact = vec![b'b'; 10 * 1024 * 1024];
    let (source, _) = world(&[("acct-a", "text/plain", &exact)]);
    assert!(
        source
            .fetch(&caller("acct-a"), &id_of(&exact), 10 * 1024 * 1024)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn bytes_that_do_not_hash_to_the_id_are_never_returned() {
    // Stored under the id of "hello", but the bytes are something else.
    let mut objects = Objects::new();
    objects.insert(
        key_of("acct-a", b"hello"),
        ("text/plain".into(), b"swapped".to_vec()),
    );
    let source = S3FileSource::new(client(start(objects).0), DEFAULT_PREFIX);
    assert_eq!(
        source
            .fetch(&caller("acct-a"), &id_of(b"hello"), 1 << 20)
            .await,
        Err(FileSourceError::Corrupt)
    );
}

#[tokio::test]
async fn a_store_that_refuses_or_is_down_is_unavailable_not_not_found() {
    // A credential the stub refuses answers 403: that is a key the store refuses, not an absent file.
    let refused = S3Client::new(S3Settings {
        endpoint: start(Objects::new()).0,
        region: "us-east-1".into(),
        bucket: BUCKET.into(),
        path_style: true,
        access_key_id: SecretString::new("AKIDOTHER"),
        secret_access_key: SecretString::new("x"),
        timeout: Duration::from_secs(5),
    })
    .unwrap();
    let source = S3FileSource::new(refused, DEFAULT_PREFIX);
    assert_eq!(
        source.fetch(&caller("acct-a"), &id_of(b"x"), 1 << 20).await,
        Err(FileSourceError::Unavailable)
    );
    // Nothing listens: the store is unavailable.
    let dead = S3FileSource::new(client("http://127.0.0.1:1".into()), DEFAULT_PREFIX);
    assert_eq!(
        dead.fetch(&caller("acct-a"), &id_of(b"x"), 1 << 20).await,
        Err(FileSourceError::Unavailable)
    );
}

#[tokio::test]
async fn a_prefix_other_than_the_default_is_used() {
    let id = FileId::parse(&id_of(b"hi")).unwrap();
    let mut objects = Objects::new();
    objects.insert(
        object_key("people/", "acct-a", &id),
        ("text/plain".into(), b"hi".to_vec()),
    );
    let source = S3FileSource::new(client(start(objects).0), "people");
    assert!(
        source
            .fetch(&caller("acct-a"), &id_of(b"hi"), 1 << 20)
            .await
            .is_ok()
    );
}

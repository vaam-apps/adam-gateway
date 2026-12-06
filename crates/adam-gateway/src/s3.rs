//! A read-only client of an S3-compatible store (ADR-AG-0008): list the keys under a prefix and read one object. Nothing
//! here writes or deletes: the client has no call that could use more than a read. The reconciler reads with
//! [`ObjectSource::get`], which undoes gzip. A person's file (ADR-AG-0009) is read with [`S3Client::get_raw`], which does
//! not: the bytes come back as stored, and no more than the caller's limit is ever held.
//!
//! The requests are signed with AWS Signature Version 4 (`GET`, an empty body, the headers `host`,
//! `x-amz-content-sha256` and `x-amz-date`), made with `hmac` and `sha2` (RustCrypto) rather than a full SDK: two calls
//! are all the reconciler makes, and an SDK would bring a large dependency graph into a binary that serves callers.
//! `tests` below check the signature against the two examples in AWS's own documentation.

use std::fmt::Write as _;
use std::io::Read as _;
use std::time::Duration;

use adam_service::config::file::SecretString;
use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit as _, Mac as _};
use sha2::{Digest as _, Sha256};

/// The largest object the reconciler reads, compressed (the collector's objects are far smaller).
const MAX_OBJECT_BYTES: usize = 256 * 1024 * 1024;
/// The largest an object may grow to when it is decompressed.
const MAX_INFLATED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// The SHA-256 of an empty body: every request here has one.
const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Why a read of the store failed. It names no key's content and no credential.
#[derive(Debug, thiserror::Error)]
pub enum S3Error {
    /// The store did not answer.
    #[error("the object store did not answer")]
    Transport,
    /// The store answered with a status that is not a success.
    #[error("the object store answered {0}")]
    Status(u16),
    /// The answer is not what the store's API says (a listing that does not parse, an object too large).
    #[error("the object store's answer is malformed: {0}")]
    Malformed(&'static str),
    /// A raw read ([`S3Client::get_raw`]): the object is over the limit the caller set. It was refused from its
    /// `Content-Length`, or when its body passed the limit; the rest was not read.
    #[error("the object is over the limit")]
    TooLarge,
}

/// An object read as stored: no gzip undone, at most the caller's limit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawObject {
    /// The bytes as the store holds them.
    pub bytes: Bytes,
    /// The `Content-Type` the object was stored with, if the store sent one.
    pub content_type: Option<String>,
}

/// What the reconciler reads: the keys under a prefix, and an object's bytes (decompressed when they are gzip).
#[async_trait]
pub trait ObjectSource: Send + Sync {
    /// Every key under `prefix`, in the store's order. Follows the store's pages.
    ///
    /// # Errors
    /// [`S3Error`] when a page cannot be read.
    async fn list(&self, prefix: &str) -> Result<Vec<String>, S3Error>;

    /// The object's content. gzip is undone here.
    ///
    /// # Errors
    /// [`S3Error`] when it cannot be read or is too large.
    async fn get(&self, key: &str) -> Result<Vec<u8>, S3Error>;
}

/// Where the store is and the credential that reads it.
#[derive(Clone, Debug)]
pub struct S3Settings {
    /// The endpoint's URL, such as `https://s3.example.com`. With no endpoint set, AWS's regional one.
    pub endpoint: String,
    /// The signing region.
    pub region: String,
    /// The bucket.
    pub bucket: String,
    /// `true`: `{endpoint}/{bucket}/{key}` (what S3-compatible stores take). `false`: `{bucket}.{host}`.
    pub path_style: bool,
    /// The read-only access key id.
    pub access_key_id: SecretString,
    /// The read-only secret access key.
    pub secret_access_key: SecretString,
    /// The longest one request may take.
    pub timeout: Duration,
}

/// The client over HTTPS.
#[derive(Debug)]
pub struct S3Client {
    http: reqwest::Client,
    settings: S3Settings,
}

impl S3Client {
    /// A client for `settings`.
    ///
    /// # Errors
    /// When the HTTP client cannot be built.
    pub fn new(settings: S3Settings) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .timeout(settings.timeout)
            .build()?;
        Ok(Self { http, settings })
    }

    /// `(url, host header, canonical path)` of a request for `key` (empty for the bucket itself) and its query.
    fn target(&self, key: &str, query: &str) -> Result<(String, String, String), S3Error> {
        let endpoint = self.settings.endpoint.trim_end_matches('/');
        let (scheme, host) = endpoint
            .split_once("://")
            .ok_or(S3Error::Malformed("the endpoint has no scheme"))?;
        let (host, path) = if self.settings.path_style {
            (
                host.to_owned(),
                format!("/{}{}", self.settings.bucket, slash(key)),
            )
        } else {
            (
                format!("{}.{host}", self.settings.bucket),
                if key.is_empty() {
                    "/".to_owned()
                } else {
                    format!("/{key}")
                },
            )
        };
        let canonical_path = encode_path(&path);
        let url = if query.is_empty() {
            format!("{scheme}://{host}{canonical_path}")
        } else {
            format!("{scheme}://{host}{canonical_path}?{query}")
        };
        Ok((url, host, canonical_path))
    }

    /// A signed `GET` of `key` with `query`, answered as it came: the status is the caller's to judge.
    async fn send_signed(
        &self,
        key: &str,
        query: &[(&str, &str)],
    ) -> Result<reqwest::Response, S3Error> {
        let canonical_query = canonical_query(query);
        let (url, host, path) = self.target(key, &canonical_query)?;
        let now = Utc::now();
        let signed = sign(&Request {
            method: "GET",
            host: &host,
            path: &path,
            query: &canonical_query,
            extra_headers: &[],
            now,
            region: &self.settings.region,
            access_key_id: self.settings.access_key_id.expose(),
            secret_access_key: self.settings.secret_access_key.expose(),
        });
        self.http
            .get(&url)
            .header("x-amz-date", signed.amz_date)
            .header("x-amz-content-sha256", EMPTY_SHA256)
            .header("authorization", signed.authorization)
            .send()
            .await
            .map_err(|_| S3Error::Transport)
    }

    async fn get_signed(&self, key: &str, query: &[(&str, &str)]) -> Result<Vec<u8>, S3Error> {
        let response = self.send_signed(key, query).await?;
        let status = response.status();
        if !status.is_success() {
            return Err(S3Error::Status(status.as_u16()));
        }
        if response
            .content_length()
            .is_some_and(|n| n > MAX_OBJECT_BYTES as u64)
        {
            return Err(S3Error::Malformed("an object is too large"));
        }
        let bytes = response.bytes().await.map_err(|_| S3Error::Transport)?;
        if bytes.len() > MAX_OBJECT_BYTES {
            return Err(S3Error::Malformed("an object is too large"));
        }
        Ok(bytes.to_vec())
    }

    /// The object `key` as the store holds it, at most `max` bytes: **no gzip is undone**, so a file that is itself a
    /// gzip stream comes back as the gzip stream. An object whose `Content-Length` is over `max` is refused before its
    /// body is read, and a body that has no length is read only as far as `max` (a `Transfer-Encoding: chunked` answer
    /// cannot pass it). An absent object (a 404) is `Ok(None)`.
    ///
    /// # Errors
    /// [`S3Error::TooLarge`] over `max`, [`S3Error::Status`] for any other status that is not a success (a 403 is not
    /// "absent": it is a key the store refuses), [`S3Error::Transport`] when the store or the body fails.
    pub async fn get_raw(&self, key: &str, max: usize) -> Result<Option<RawObject>, S3Error> {
        let mut response = self.send_signed(key, &[]).await?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(S3Error::Status(status.as_u16()));
        }
        if response.content_length().is_some_and(|n| n > max as u64) {
            return Err(S3Error::TooLarge);
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| S3Error::Transport)? {
            if body.len() + chunk.len() > max {
                return Err(S3Error::TooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Some(RawObject {
            bytes: Bytes::from(body),
            content_type,
        }))
    }
}

fn slash(key: &str) -> String {
    if key.is_empty() {
        String::new()
    } else {
        format!("/{key}")
    }
}

#[async_trait]
impl ObjectSource for S3Client {
    async fn list(&self, prefix: &str) -> Result<Vec<String>, S3Error> {
        let mut keys = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut query = vec![("list-type", "2"), ("prefix", prefix)];
            if let Some(token) = &token {
                query.push(("continuation-token", token));
            }
            let page = self.get_signed("", &query).await?;
            let page = String::from_utf8(page).map_err(|_| S3Error::Malformed("a listing"))?;
            let listing = parse_listing(&page)?;
            keys.extend(listing.keys);
            match listing.next {
                Some(next) if listing.truncated => token = Some(next),
                _ => return Ok(keys),
            }
        }
    }

    async fn get(&self, key: &str) -> Result<Vec<u8>, S3Error> {
        let bytes = self.get_signed(key, &[]).await?;
        tokio::task::spawn_blocking(move || inflate(&bytes))
            .await
            .map_err(|_| S3Error::Malformed("an object could not be read"))?
    }
}

/// gzip undone (one or several members, as the collector or a copy of its objects may write them), or the bytes as they
/// are when they do not start with the gzip magic.
///
/// # Errors
/// [`S3Error::Malformed`] when the stream is corrupt or inflates past the bound.
pub fn inflate(bytes: &[u8]) -> Result<Vec<u8>, S3Error> {
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        flate2::read::MultiGzDecoder::new(bytes)
            .take(MAX_INFLATED_BYTES + 1)
            .read_to_end(&mut out)
            .map_err(|_| S3Error::Malformed("an object is not valid gzip"))?;
        if out.len() as u64 > MAX_INFLATED_BYTES {
            return Err(S3Error::Malformed("an object inflates past the bound"));
        }
        Ok(out)
    } else {
        Ok(bytes.to_vec())
    }
}

/// One page of `ListObjectsV2`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Listing {
    /// The keys of this page.
    pub keys: Vec<String>,
    /// Whether more pages follow.
    pub truncated: bool,
    /// The token of the next page.
    pub next: Option<String>,
}

/// Read a `ListObjectsV2` answer. It takes the `Key` of each `Contents` and the paging fields, nothing else.
///
/// # Errors
/// [`S3Error::Malformed`] when a tag is left open.
pub fn parse_listing(xml: &str) -> Result<Listing, S3Error> {
    let mut listing = Listing::default();
    // What lies outside the `Contents` blocks: the paging fields (S3 writes `IsTruncated` before them and the token after).
    let mut outside = String::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<Contents>") {
        outside.push_str(&rest[..start]);
        let after = &rest[start + "<Contents>".len()..];
        let end = after
            .find("</Contents>")
            .ok_or(S3Error::Malformed("a listing"))?;
        if let Some(key) = tag(&after[..end], "Key") {
            listing.keys.push(unescape(key));
        }
        rest = &after[end + "</Contents>".len()..];
    }
    outside.push_str(rest);
    listing.truncated = tag(&outside, "IsTruncated").is_some_and(|v| v.trim() == "true");
    listing.next = tag(&outside, "NextContinuationToken").map(unescape);
    Ok(listing)
}

fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(&xml[start..end])
}

fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let replaced = [
            ("&amp;", '&'),
            ("&lt;", '<'),
            ("&gt;", '>'),
            ("&quot;", '"'),
            ("&apos;", '\''),
        ]
        .iter()
        .find(|(entity, _)| tail.starts_with(entity));
        if let Some((entity, ch)) = replaced {
            out.push(*ch);
            rest = &tail[entity.len()..];
        } else if let Some(end) = tail.find(';')
            && let Some(number) = tail[1..end].strip_prefix('#')
            && let Some(ch) = number
                .strip_prefix(['x', 'X'])
                .map_or_else(
                    || number.parse().ok(),
                    |hex| u32::from_str_radix(hex, 16).ok(),
                )
                .and_then(char::from_u32)
        {
            out.push(ch);
            rest = &tail[end + 1..];
        } else {
            out.push('&');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

/// A URI component as SigV4 encodes it: letters, digits and `-_.~` stay, everything else is `%XX`.
fn encode(text: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            b'/' if keep_slash => out.push('/'),
            other => {
                let _ = write!(out, "%{other:02X}");
            }
        }
    }
    out
}

fn encode_path(path: &str) -> String {
    encode(path, true)
}

/// The canonical query string: each name and value encoded, sorted by name, then value.
fn canonical_query(query: &[(&str, &str)]) -> String {
    let mut pairs: Vec<(String, String)> = query
        .iter()
        .map(|(k, v)| (encode(k, false), encode(v, false)))
        .collect();
    pairs.sort();
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// What is signed.
struct Request<'a> {
    method: &'a str,
    host: &'a str,
    /// Already encoded.
    path: &'a str,
    /// Already canonical.
    query: &'a str,
    /// Headers beyond the three always signed, as `(lower-case name, value)`.
    extra_headers: &'a [(&'a str, &'a str)],
    now: DateTime<Utc>,
    region: &'a str,
    access_key_id: &'a str,
    secret_access_key: &'a str,
}

struct Signed {
    amz_date: String,
    authorization: String,
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    // An HMAC key has no invalid length: the error arm is unreachable, and returns nothing rather than panic.
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(key) else {
        return Vec::new();
    };
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

fn sign(request: &Request<'_>) -> Signed {
    let amz_date = request.now.format("%Y%m%dT%H%M%SZ").to_string();
    let day = &amz_date[..8];
    let mut headers: Vec<(&str, &str)> = vec![
        ("host", request.host),
        ("x-amz-content-sha256", EMPTY_SHA256),
        ("x-amz-date", &amz_date),
    ];
    headers.extend_from_slice(request.extra_headers);
    headers.sort_by_key(|(name, _)| *name);
    let canonical_headers: String = headers
        .iter()
        .map(|(name, value)| format!("{name}:{}\n", value.trim()))
        .collect();
    let signed_headers = headers
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(";");
    let canonical = format!(
        "{}\n{}\n{}\n{canonical_headers}\n{signed_headers}\n{EMPTY_SHA256}",
        request.method, request.path, request.query
    );
    let scope = format!("{day}/{}/s3/aws4_request", request.region);
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex::encode(Sha256::digest(canonical.as_bytes()))
    );
    let key = hmac(format!("AWS4{}", request.secret_access_key).as_bytes(), day);
    let key = hmac(&key, request.region);
    let key = hmac(&key, "s3");
    let key = hmac(&key, "aws4_request");
    let signature = hex::encode(hmac(&key, &to_sign));
    Signed {
        authorization: format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            request.access_key_id
        ),
        amz_date,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACCESS: &str = "AKIAIOSFODNN7EXAMPLE";
    const SECRET: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";

    fn at() -> DateTime<Utc> {
        "2013-05-24T00:00:00Z".parse().unwrap()
    }

    // AWS's "Signature Calculations for the Authorization Header", example: GET Object (with a Range header).
    #[test]
    fn the_signature_of_awss_get_object_example() {
        let signed = sign(&Request {
            method: "GET",
            host: "examplebucket.s3.amazonaws.com",
            path: "/test.txt",
            query: "",
            extra_headers: &[("range", "bytes=0-9")],
            now: at(),
            region: "us-east-1",
            access_key_id: ACCESS,
            secret_access_key: SECRET,
        });
        assert_eq!(signed.amz_date, "20130524T000000Z");
        assert_eq!(
            signed.authorization,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
             Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    // The same page's example: GET Bucket (List Objects), `?max-keys=2&prefix=J`.
    #[test]
    fn the_signature_of_awss_list_objects_example() {
        let signed = sign(&Request {
            method: "GET",
            host: "examplebucket.s3.amazonaws.com",
            path: "/",
            query: &canonical_query(&[("prefix", "J"), ("max-keys", "2")]),
            extra_headers: &[],
            now: at(),
            region: "us-east-1",
            access_key_id: ACCESS,
            secret_access_key: SECRET,
        });
        assert_eq!(
            signed.authorization,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;x-amz-content-sha256;x-amz-date, \
             Signature=34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"
        );
    }

    #[test]
    fn a_name_and_a_value_are_encoded_and_sorted() {
        assert_eq!(
            canonical_query(&[("prefix", "a b/c"), ("list-type", "2")]),
            "list-type=2&prefix=a%20b%2Fc"
        );
        assert_eq!(encode_path("/b/year=2026/x y"), "/b/year%3D2026/x%20y");
    }

    #[test]
    fn a_listing_has_its_keys_unescaped_and_its_paging_fields() {
        let xml = "<ListBucketResult><Name>b</Name><Prefix>p/</Prefix><KeyCount>2</KeyCount>\
            <IsTruncated>true</IsTruncated><Contents><Key>p/a&amp;b.json.gz</Key><Size>1</Size></Contents>\
            <Contents><Key>p/c.json.gz</Key></Contents><NextContinuationToken>t1+/=</NextContinuationToken>\
            </ListBucketResult>";
        let listing = parse_listing(xml).unwrap();
        assert_eq!(listing.keys, ["p/a&b.json.gz", "p/c.json.gz"]);
        assert!(listing.truncated);
        assert_eq!(listing.next.as_deref(), Some("t1+/="));
        assert!(parse_listing("<ListBucketResult><Contents><Key>x").is_err());
        assert_eq!(unescape("a&#65;&#x42;&bogus;"), "aAB&bogus;");
    }

    #[test]
    fn gzip_is_undone_and_plain_bytes_pass() {
        use std::io::Write as _;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(b"{\"a\":1}").unwrap();
        let gz = encoder.finish().unwrap();
        assert_eq!(inflate(&gz).unwrap(), b"{\"a\":1}");
        assert_eq!(inflate(b"{\"a\":1}").unwrap(), b"{\"a\":1}");
        assert!(inflate(&[0x1f, 0x8b, 0, 1, 2]).is_err());
    }
}

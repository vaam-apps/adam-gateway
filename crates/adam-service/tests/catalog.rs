//! `/.well-known/api-catalog` (ADR-0070, RFC 9727): the headers, the document, `HEAD`, the cache and the rules.

use adam_service::catalog::{Catalog, CatalogSection, PROFILE, WELL_KNOWN_PATH};
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const SECTION: &str = r#"
baseUrl: https://api.example.test
apis:
  - anchor: /v1
    title: Orders API v1
    serviceDesc:
      - { href: /v1/openapi.json, type: "application/vnd.oai.openapi+json;version=3.1" }
    serviceDoc:
      - { href: https://docs.example.test/orders, type: text/html }
    status:
      - { href: /healthz, type: application/json }
    serviceMeta:
      - { href: /v1/policies, type: application/json, title: Usage policy }
catalogs:
  - https://other.example.test/.well-known/api-catalog
"#;

fn section(yaml: &str) -> CatalogSection {
    serde_yaml_ng::from_str(yaml).unwrap()
}

fn catalog() -> Catalog {
    Catalog::from_section(&section(SECTION)).unwrap()
}

async fn call(
    method: Method,
    headers: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut request = Request::builder().method(method).uri(WELL_KNOWN_PATH);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = catalog()
        .router()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    (
        parts.status,
        parts.headers,
        body.collect().await.unwrap().to_bytes().to_vec(),
    )
}

#[tokio::test]
async fn get_answers_a_linkset_with_the_profile_and_needs_no_credential() {
    let (status, headers, body) = call(Method::GET, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CONTENT_TYPE],
        format!("application/linkset+json; profile=\"{PROFILE}\"")
    );
    assert_eq!(
        headers[header::LINK],
        "<https://api.example.test/.well-known/api-catalog>; rel=\"api-catalog\""
    );
    assert_eq!(headers[header::CACHE_CONTROL], "public, max-age=300");
    assert_eq!(headers[header::CONTENT_LENGTH], body.len().to_string());
    let document: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        document,
        json!({"linkset": [
            {
                "anchor": "https://api.example.test/.well-known/api-catalog",
                "item": [{"href": "https://api.example.test/v1", "title": "Orders API v1"}],
                "api-catalog": [{"href": "https://other.example.test/.well-known/api-catalog"}]
            },
            {
                "anchor": "https://api.example.test/v1",
                "service-desc": [{"href": "https://api.example.test/v1/openapi.json", "type": "application/vnd.oai.openapi+json;version=3.1"}],
                "service-doc": [{"href": "https://docs.example.test/orders", "type": "text/html"}],
                "status": [{"href": "https://api.example.test/healthz", "type": "application/json"}],
                "service-meta": [{"href": "https://api.example.test/v1/policies", "type": "application/json", "title": "Usage policy"}]
            }
        ]})
    );
}

#[tokio::test]
async fn head_has_the_headers_of_get_and_no_body() {
    let (_, get_headers, get_body) = call(Method::GET, &[]).await;
    let (status, head_headers, head_body) = call(Method::HEAD, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(head_body.is_empty());
    assert_eq!(
        head_headers[header::CONTENT_TYPE],
        get_headers[header::CONTENT_TYPE]
    );
    assert_eq!(head_headers[header::LINK], get_headers[header::LINK]);
    assert_eq!(
        head_headers[header::CONTENT_LENGTH],
        get_body.len().to_string()
    );
}

#[tokio::test]
async fn accept_is_ignored_and_other_methods_are_refused() {
    let (status, headers, _) = call(Method::GET, &[("accept", "text/html")]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("application/linkset+json")
    );
    let (status, headers, _) = call(Method::POST, &[]).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert!(headers.contains_key(header::ALLOW));
}

#[tokio::test]
async fn a_matching_etag_is_a_304_without_a_body() {
    let (_, headers, _) = call(Method::GET, &[]).await;
    let etag = headers[header::ETAG].to_str().unwrap().to_owned();
    let (status, headers, body) = call(
        Method::GET,
        &[("if-none-match", &format!("\"nope\", W/{etag}"))],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    assert_eq!(headers[header::ETAG].to_str().unwrap(), etag);
    let (status, ..) = call(Method::GET, &[("if-none-match", "\"other\"")]).await;
    assert_eq!(status, StatusCode::OK);
}

fn keys(yaml: &str) -> Vec<String> {
    section(yaml)
        .rules("catalog")
        .iter()
        .map(|error| error.to_string())
        .collect()
}

#[test]
fn the_rules_name_the_key_and_never_the_value() {
    let errors = keys(
        r#"
baseUrl: https://api.example.test/prefix
apis: []
"#,
    );
    assert_eq!(errors.len(), 1);
    assert!(errors[0].starts_with("catalog.baseUrl:"));

    let errors = keys(
        r#"
baseUrl: https://api.example.test
maxAgeSecs: 0
apis:
  - anchor: /v1?x=secret-token
    title: ""
    status: []
  - anchor: /v2
    title: Two
    serviceDoc: [{ href: "https://user:hunter2@docs.example.test/" }]
    status: [{ href: /admin/health }]
  - anchor: /v2
    title: Dup
    serviceDoc: [{ href: "/docs#frag" }]
    status: [{ href: /healthz, type: nonsense }]
"#,
    );
    let all = errors.join("\n");
    for expected in [
        "catalog.maxAgeSecs",
        "catalog.apis[0].anchor: must not carry a query",
        "catalog.apis[0].title",
        "catalog.apis[0]: needs a serviceDesc or a serviceDoc link",
        "catalog.apis[0].status: needs a status link",
        "catalog.apis[1].serviceDoc[0].href: must not carry credentials",
        "catalog.apis[1].status[0].href: names an internal path",
        "catalog.apis[2].anchor: is listed twice",
        "catalog.apis[2].serviceDoc[0].href: must not carry a fragment",
        "catalog.apis[2].status[0].type",
    ] {
        assert!(all.contains(expected), "missing {expected:?} in:\n{all}");
    }
    assert!(!all.contains("hunter2") && !all.contains("secret-token"));
}

#[test]
fn an_unknown_key_is_refused_at_every_level() {
    let bad =
        serde_yaml_ng::from_str::<CatalogSection>("baseUrl: https://a.test\napis: []\nextra: 1\n");
    assert!(bad.is_err());
    let bad = serde_yaml_ng::from_str::<CatalogSection>(
        "baseUrl: https://a.test\napis:\n  - { anchor: /v1, title: T, status: [{ href: /h, rel: x }] }\n",
    );
    assert!(bad.is_err());
}

#[test]
fn build_returns_the_same_refusals_as_rules() {
    let bad = section("baseUrl: https://a.test\napis: []\n");
    let built: Vec<String> = bad
        .build()
        .unwrap_err()
        .iter()
        .map(ToString::to_string)
        .collect();
    let rules: Vec<String> = bad
        .rules("catalog")
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(built, rules);
    assert_eq!(built, ["catalog.apis: name at least one API"]);
}

#[test]
fn an_internal_path_hidden_by_encoding_is_refused() {
    let all = keys(
        r#"
baseUrl: https://api.example.test
apis:
  - anchor: /v1
    title: One
    serviceDoc: [{ href: "/adm%69n/docs" }]
    status: [{ href: "/actuator;x/health" }]
"#,
    )
    .join("\n");
    assert!(all.contains("catalog.apis[0].serviceDoc[0].href: names an internal path"));
    assert!(all.contains("catalog.apis[0].status[0].href: names an internal path"));
}

/// The file's JSON Schema is a mirror of the crate's section (the crate derives none). It must
/// accept what the crate accepts and refuse an unknown key at every level, as the crate does.
#[test]
fn the_files_schema_matches_the_crates_section() {
    let schema: Value = schemars::schema_for!(CatalogSection).into();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let full: Value = serde_yaml_ng::from_str(SECTION).unwrap();
    assert!(validator.is_valid(&full));
    // Every key the crate serializes is a key the schema knows.
    let reparsed = serde_json::to_value(&section(SECTION).0).unwrap();
    assert!(validator.is_valid(&reparsed));
    for bad in [
        json!({"baseUrl": "https://a.test", "apis": [], "extra": 1}),
        json!({"baseUrl": "https://a.test", "apis": [{"anchor": "/v1", "title": "T", "status": [{"href": "/h", "rel": "x"}], "extra": 1}]}),
        json!({"apis": []}),
        json!({"baseUrl": "https://a.test", "apis": [{"anchor": "/v1", "title": "T"}]}),
    ] {
        assert!(!validator.is_valid(&bad), "{bad}");
    }
}

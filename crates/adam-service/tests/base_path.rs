//! `listen.basePath`: the rule, the nesting, and the catalogue's links under it.

use adam_service::base_path::BasePath;
use adam_service::catalog::CatalogSection;
use adam_service::config::file::FileError;
use adam_service::config::startup::ListenSection;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use serde_json::Value;
use tower::ServiceExt;

const SECTION: &str = r#"
baseUrl: https://api.example.test
apis:
  - anchor: /v1
    title: Orders API v1
    serviceDesc:
      - { href: /v1/openapi.json, type: application/json }
    serviceDoc:
      - { href: https://docs.example.test/orders, type: text/html }
    status:
      - { href: /healthz }
    serviceMeta:
      - { href: /v1/policies, title: Usage policy }
catalogs:
  - /other/.well-known/api-catalog
"#;

fn listen(yaml: &str) -> ListenSection {
    serde_yaml_ng::from_str(yaml).unwrap()
}

#[test]
fn the_listen_section_takes_a_base_path_and_refuses_a_bad_one() {
    assert!(listen("{}").base_path().is_root());
    assert_eq!(
        listen("{ basePath: /orders }").base_path().as_str(),
        "/orders"
    );
    assert!(listen("{ basePath: /orders }").rules("listen").is_empty());
    let errors = listen("{ basePath: orders/ }").rules("listen");
    assert_eq!(errors.len(), 1);
    match &errors[0] {
        FileError::Rule { key, reason } => {
            assert_eq!(key, "listen.basePath");
            assert!(
                !reason.contains("orders/"),
                "the reason never repeats the value"
            );
        }
        other => panic!("expected a rule, got {other:?}"),
    }
}

async fn status(router: &Router, path: &str) -> StatusCode {
    router
        .clone()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn nest_moves_the_business_routes_and_nothing_else() {
    let business = || {
        Router::new()
            .route("/v1/orders", get(|| async { "orders" }))
            .route("/", get(|| async { "root" }))
    };
    let probes = Router::new().route("/healthz", get(|| async { "ok" }));

    let base = BasePath::parse("/orders-api").unwrap();
    let app = base.nest(business()).merge(probes.clone());
    assert_eq!(status(&app, "/orders-api/v1/orders").await, StatusCode::OK);
    assert_eq!(status(&app, "/orders-api").await, StatusCode::OK);
    assert_eq!(status(&app, "/v1/orders").await, StatusCode::NOT_FOUND);
    assert_eq!(status(&app, "/healthz").await, StatusCode::OK);
    assert_eq!(
        status(&app, "/orders-api/healthz").await,
        StatusCode::NOT_FOUND
    );

    let app = BasePath::root().nest(business()).merge(probes);
    assert_eq!(status(&app, "/v1/orders").await, StatusCode::OK);
    assert_eq!(status(&app, "/").await, StatusCode::OK);
}

#[test]
fn the_catalogue_links_carry_the_base_path_but_status_and_catalogs_do_not() {
    let section: CatalogSection = serde_yaml_ng::from_str(SECTION).unwrap();
    let base = BasePath::parse("/orders-api").unwrap();
    let catalog = base.catalog(&section).build().unwrap();
    let document: Value = serde_json::from_slice(catalog.body()).unwrap();
    let origin = "https://api.example.test";
    assert_eq!(
        catalog.url(),
        format!("{origin}/.well-known/api-catalog"),
        "the catalogue itself stays at the well-known path"
    );
    let own = &document["linkset"][0];
    assert_eq!(own["item"][0]["href"], format!("{origin}/orders-api/v1"));
    assert_eq!(
        own["api-catalog"][0]["href"],
        format!("{origin}/other/.well-known/api-catalog")
    );
    let api = &document["linkset"][1];
    assert_eq!(api["anchor"], format!("{origin}/orders-api/v1"));
    assert_eq!(
        api["service-desc"][0]["href"],
        format!("{origin}/orders-api/v1/openapi.json")
    );
    assert_eq!(
        api["service-doc"][0]["href"],
        "https://docs.example.test/orders"
    );
    assert_eq!(
        api["service-meta"][0]["href"],
        format!("{origin}/orders-api/v1/policies")
    );
    assert_eq!(api["status"][0]["href"], format!("{origin}/healthz"));

    assert_eq!(
        BasePath::root().catalog(&section),
        section,
        "`/` changes nothing"
    );
}

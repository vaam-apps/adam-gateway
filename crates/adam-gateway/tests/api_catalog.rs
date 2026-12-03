//! `/.well-known/api-catalog` on the gateway (ADR-0070): public like the probes and the model list, while a call to
//! `/v1/responses` still needs the edge's verified headers.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::path::Path;

use adam_service::catalog::{
    Catalog,
    testing::{assert_golden, chart_section},
};
use common::{Options, start};
use serde_json::json;

fn chart_catalog() -> Catalog {
    Catalog::from_section(&chart_section(Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../charts/adam-gateway/values.yaml"
    ))))
    .expect("the chart's default catalogue passes its own rules")
}

/// The chart's default `config.catalog` is exactly what a deployment that overrides nothing serves.
#[test]
fn the_charts_default_is_the_golden_document() {
    assert_golden(
        &chart_catalog(),
        Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/golden/api-catalog.json"
        )),
    );
}

#[tokio::test]
async fn the_catalogue_needs_no_edge_header_and_the_call_still_does() {
    let h = start(Options {
        catalog: Some(chart_catalog()),
        ..Options::default()
    })
    .await;
    let url = format!("{}/.well-known/api-catalog", h.base);
    let get = h.client.get(&url).send().await.unwrap();
    assert_eq!(get.status(), 200);
    assert_eq!(
        get.headers()["content-type"],
        "application/linkset+json; profile=\"https://www.rfc-editor.org/info/rfc9727\""
    );
    let body = get.bytes().await.unwrap();
    assert_eq!(&body, chart_catalog().body());
    let head = h.client.head(&url).send().await.unwrap();
    assert_eq!(head.status(), 200);
    assert!(
        head.headers()["link"]
            .to_str()
            .unwrap()
            .contains("rel=\"api-catalog\"")
    );

    // No `x-edge-verified`: the model call is refused, the catalogue is not.
    let call = h
        .client
        .post(format!("{}/openai/v1/responses", h.base))
        .json(&json!({"model": "m-json", "input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(call.status(), 401);
}

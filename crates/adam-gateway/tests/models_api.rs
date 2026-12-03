//! The two model lists as callers read them (ADR-0058, amended 2026-12-03): the OpenAI surface carries OpenRouter's entry,
//! the Anthropic surface Anthropic's `ModelInfo` and its paging. Neither needs an identity; an unknown id is a 404 in the
//! error shape of the surface it was asked on.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use common::{Harness, Options, entry, start};
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// Three models released one day apart, named so that the id order is not the release order.
async fn gateway() -> Harness {
    let mut old = entry("m-a-old", "old", &["text"]);
    old.created = 1_790_000_000;
    let mut mid = entry("m-b-mid", "mid", &["text"]);
    mid.created = 1_790_086_400;
    let mut new = entry("m-c-new", "new", &["text"]);
    new.created = 1_790_172_800;
    start(Options {
        models: Some(vec![old, mid, new]),
        ..Options::default()
    })
    .await
}

async fn get(gw: &Harness, path: &str) -> (u16, Value) {
    let response = gw
        .client
        .get(format!("{}{path}", gw.base))
        .send()
        .await
        .unwrap();
    (response.status().as_u16(), response.json().await.unwrap())
}

fn keys(value: &Value) -> BTreeSet<&str> {
    value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect()
}

#[tokio::test]
async fn the_openai_list_is_openais_list_with_openrouters_entry() {
    let gw = gateway().await;
    let (status, list) = get(&gw, "/openai/v1/models").await;
    assert_eq!(status, 200);
    assert_eq!(list["object"], "list");
    let entry = &list["data"][0];
    // OpenAI's own fields, and every field of OpenRouter's entry the gateway can state.
    let want: BTreeSet<&str> = [
        "id",
        "object",
        "created",
        "owned_by",
        "canonical_slug",
        "hugging_face_id",
        "name",
        "description",
        "context_length",
        "architecture",
        "pricing",
        "top_provider",
        "per_request_limits",
        "supported_parameters",
        "default_parameters",
        "reasoning",
        "expiration_date",
        "knowledge_cutoff",
        "is_open_weight",
        "supported_voices",
    ]
    .into();
    assert_eq!(keys(entry), want);
    assert_eq!(
        keys(&entry["architecture"]),
        [
            "input_modalities",
            "instruct_type",
            "modality",
            "output_modalities",
            "tokenizer"
        ]
        .into()
    );
    assert_eq!(
        keys(&entry["top_provider"]),
        ["context_length", "is_moderated", "max_completion_tokens"].into()
    );
    assert_eq!(entry["object"], "model");
    assert!(entry["pricing"]["prompt"].is_string() && entry["pricing"]["completion"].is_string());
}

#[tokio::test]
async fn the_anthropic_list_is_anthropics_list_newest_first() {
    let gw = gateway().await;
    let (status, list) = get(&gw, "/anthropic/v1/models").await;
    assert_eq!(status, 200);
    assert_eq!(
        keys(&list),
        ["data", "first_id", "has_more", "last_id"].into()
    );
    let ids: Vec<&str> = list["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["m-c-new", "m-b-mid", "m-a-old"]);
    assert_eq!(
        (list["first_id"].as_str(), list["last_id"].as_str()),
        (Some("m-c-new"), Some("m-a-old"))
    );
    assert_eq!(list["has_more"], false);
    let model = &list["data"][0];
    // `BetaModelInfo`: every key is there; the stable `ModelInfo` is the four a client of it reads.
    assert_eq!(
        keys(model),
        [
            "allowed_fallback_models",
            "capabilities",
            "created_at",
            "deprecated_at",
            "display_name",
            "id",
            "lifecycle",
            "line",
            "max_input_tokens",
            "max_tokens",
            "retires_at",
            "type",
        ]
        .into()
    );
    assert_eq!(model["type"], "model");
    assert_eq!(model["display_name"], "Test m-c-new");
    assert_eq!(model["created_at"], "2026-09-23T14:13:20Z");
    assert_eq!(model["lifecycle"], "active");
    assert_eq!(model["allowed_fallback_models"], json!([]));
}

#[tokio::test]
async fn the_anthropic_list_pages_both_ways() {
    let gw = gateway().await;
    let (_, forward) = get(&gw, "/anthropic/v1/models?limit=1").await;
    assert_eq!(
        (forward["first_id"].as_str(), forward["has_more"].clone()),
        (Some("m-c-new"), json!(true))
    );
    let (_, next) = get(&gw, "/anthropic/v1/models?limit=1&after_id=m-c-new").await;
    assert_eq!(
        (next["first_id"].as_str(), next["has_more"].clone()),
        (Some("m-b-mid"), json!(true))
    );
    let (_, last) = get(&gw, "/anthropic/v1/models?limit=5&after_id=m-b-mid").await;
    assert_eq!(
        (last["last_id"].as_str(), last["has_more"].clone()),
        (Some("m-a-old"), json!(false))
    );
    let (_, back) = get(&gw, "/anthropic/v1/models?limit=1&before_id=m-a-old").await;
    assert_eq!(
        (back["first_id"].as_str(), back["has_more"].clone()),
        (Some("m-b-mid"), json!(true))
    );
    let (status, bad) = get(&gw, "/anthropic/v1/models?limit=many").await;
    assert_eq!(
        (status, bad["error"]["type"].as_str()),
        (400, Some("invalid_request_error"))
    );
}

#[tokio::test]
async fn an_unknown_model_is_a_404_in_the_error_shape_of_its_surface() {
    let gw = gateway().await;
    let (status, openai) = get(&gw, "/openai/v1/models/nope").await;
    assert_eq!(status, 404);
    assert_eq!(openai["error"]["code"], "model_not_found");
    assert_eq!(openai["error"]["type"], "invalid_request_error");
    assert!(
        openai["error"]["message"]
            .as_str()
            .unwrap()
            .contains("nope")
    );
    let (status, anthropic) = get(&gw, "/anthropic/v1/models/nope").await;
    assert_eq!(status, 404);
    assert_eq!(anthropic["type"], "error");
    assert_eq!(anthropic["error"]["type"], "not_found_error");
    assert!(
        anthropic["error"]["message"]
            .as_str()
            .unwrap()
            .contains("nope")
    );
    let (status, after) = get(&gw, "/anthropic/v1/models?after_id=nope").await;
    assert_eq!(
        (status, after["error"]["type"].as_str()),
        (404, Some("not_found_error"))
    );
}

#[tokio::test]
async fn a_known_model_is_the_same_body_as_its_entry_in_the_list() {
    let gw = gateway().await;
    for (list, one) in [
        ("/openai/v1/models", "/openai/v1/models/m-b-mid"),
        ("/anthropic/v1/models", "/anthropic/v1/models/m-b-mid"),
    ] {
        let (_, all) = get(&gw, list).await;
        let (status, single) = get(&gw, one).await;
        assert_eq!(status, 200);
        let listed = all["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == "m-b-mid")
            .unwrap();
        assert_eq!(listed, &single, "{one}");
    }
}

#[tokio::test]
async fn neither_list_needs_an_identity_and_a_call_still_does() {
    // The harness runs the edge's identity: a call without its stamped headers is a 401.
    let gw = start(Options {
        ..Options::default()
    })
    .await;
    for path in [
        "/openai/v1/models",
        "/openai/v1/models/m-json",
        "/anthropic/v1/models",
        "/anthropic/v1/models/m-json",
    ] {
        let (status, _) = get(&gw, path).await;
        assert_eq!(status, 200, "{path}");
    }
    let call = gw
        .client
        .post(format!("{}/openai/v1/responses", gw.base))
        .json(&json!({"model": "m-json", "input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(call.status(), 401);
}

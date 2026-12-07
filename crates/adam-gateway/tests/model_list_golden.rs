//! The two model lists, byte for byte (ADR-0058, ADR-AG-0010 proposed). The gateway reads its models through the `Catalogue`
//! port; these goldens were captured before that port was async and caller-aware, and pin that the answers did not move.
//! To change one on purpose, replace the file in the same pull request as the behaviour that changes it.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use common::{Options, start};

async fn body(path: &str) -> (u16, String) {
    let harness = start(Options::default()).await;
    let response = harness
        .client
        .get(format!("{}{path}", harness.base))
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (status, response.text().await.unwrap())
}

#[tokio::test]
async fn the_openai_model_list_is_unchanged() {
    let (status, text) = body("/openai/v1/models").await;
    assert_eq!(status, 200);
    assert_eq!(
        text.trim_end(),
        include_str!("fixtures/models-openai.json").trim_end()
    );
}

#[tokio::test]
async fn the_openai_model_is_unchanged() {
    let (status, text) = body("/openai/v1/models/m-json").await;
    assert_eq!(status, 200);
    assert_eq!(
        text.trim_end(),
        include_str!("fixtures/model-openai-one.json").trim_end()
    );
}

#[tokio::test]
async fn the_openai_unknown_model_is_unchanged() {
    let (status, text) = body("/openai/v1/models/nope").await;
    assert_eq!(status, 404);
    assert_eq!(
        text.trim_end(),
        include_str!("fixtures/model-openai-unknown.json").trim_end()
    );
}

#[tokio::test]
async fn the_anthropic_model_list_is_unchanged() {
    let (status, text) = body("/anthropic/v1/models").await;
    assert_eq!(status, 200);
    assert_eq!(
        text.trim_end(),
        include_str!("fixtures/models-anthropic.json").trim_end()
    );
}

#[tokio::test]
async fn the_anthropic_model_and_its_unknown_are_unchanged() {
    let (status, text) = body("/anthropic/v1/models/m-json").await;
    assert_eq!(status, 200);
    assert_eq!(
        text.trim_end(),
        include_str!("fixtures/model-anthropic-one.json").trim_end()
    );
    let (status, text) = body("/anthropic/v1/models/nope").await;
    assert_eq!(status, 404);
    assert_eq!(
        text.trim_end(),
        include_str!("fixtures/model-anthropic-unknown.json").trim_end()
    );
}

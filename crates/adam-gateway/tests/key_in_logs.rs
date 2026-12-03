//! The provider key never reaches a log line or a span, on the success path and on the failure
//! paths, with the log filter at its most verbose. Its own test binary: it installs the global
//! subscriber of `adam_service::testing`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use adam_service::testing::capture_telemetry;
use common::{Options, PROVIDER_KEY, start};
use serde_json::json;

#[tokio::test]
async fn the_provider_key_and_the_prompt_are_in_no_log_line_or_span() {
    let telemetry = capture_telemetry().await;
    // The key goes through a file, as in production.
    let dir = tempfile::tempdir().unwrap();
    let key_file = dir.path().join("apiKey");
    std::fs::write(&key_file, format!("{PROVIDER_KEY}\n")).unwrap();
    let harness = start(Options {
        key_file: Some(key_file),
        ..Options::default()
    })
    .await;
    for body in [
        json!({"model": "m-json", "input": "PROMPT-IN-LOG-CHECK"}),
        json!({"model": "m-fail", "input": "PROMPT-IN-LOG-CHECK"}),
        json!({"model": "nope", "input": "PROMPT-IN-LOG-CHECK"}),
    ] {
        let _ = harness
            .post("/openai/v1/responses", &body)
            .send()
            .await
            .unwrap();
    }
    harness.usage.wait_for(1).await;
    // A call that reaches no provider.
    let _ = harness
        .client
        .post(format!("{}/openai/v1/responses", harness.base))
        .body("PROMPT-IN-LOG-CHECK")
        .send()
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    telemetry
        .assert_never_recorded(&[PROVIDER_KEY, "PROMPT-IN-LOG-CHECK"])
        .await;
    telemetry.assert_fields_allowed().await;
}

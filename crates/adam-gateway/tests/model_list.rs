//! The model list (ADR-0058, amended 2026-11-30): OpenRouter's `/api/v1/models` fields, from the file.
//! A full golden for a rich entry and for a minimal one, the rules that refuse a bad entry at load, the
//! exact price formatting, and the refusal of a `reasoning.effort` the entry does not list.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use adam_gateway::catalogue::ModelEntry;
use adam_gateway::config::{Config, FileConfig};
use adam_service::config::file::{FileError, ProcessResolver, load_str};
use common::{Options, entry, start};
use serde_json::{Value, json};

/// A file with one provider (no key) and the given `models:` block.
fn file(models: &str) -> String {
    format!(
        "usage: {{ sink: file, file: /tmp/usage.jsonl }}\ncatalog: {{ baseUrl: 'https://api.another.example', apis: [{{ anchor: /openai/v1/models, title: Models, serviceDoc: [{{ href: 'https://docs.another.example/' }}], status: [{{ href: /readyz }}] }}] }}\nproviders:\n  - id: p\n    baseUrl: http://p.invalid/v1\n    wires: [responses]\nmodels:\n{models}"
    )
}

fn load(models: &str) -> Result<Config, Vec<FileError>> {
    load_str::<FileConfig>("test.yaml", &file(models), &ProcessResolver)
        .and_then(|loaded| Config::from_file(&loaded))
}

fn errors_of(models: &str) -> String {
    load(models)
        .expect_err("refused")
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

fn only(models: &str) -> ModelEntry {
    load(models).expect("valid").models.remove(0)
}

const RICH: &str = r#"
  - id: rich-1
    name: Rich One
    description: A model with every field set.
    canonicalSlug: acme/rich-1-20261130
    huggingFaceId: acme/Rich-1
    modality: text+image->text
    tokenizer: Qwen
    instructType: chatml
    isModerated: true
    expirationDate: 2027-06-30
    knowledgeCutoff: 2026-04-01
    isOpenWeight: true
    provider: p
    providerModel: acme/rich-1
    created: 1790000000
    contextLength: 131072
    topProviderContextLength: 65536
    maxCompletionTokens: 8192
    inputModalities: [text, image]
    supportedParameters: [tools, temperature, top_p, max_tokens, reasoning]
    perRequestLimits: { promptTokens: 100000, completionTokens: 8000 }
    defaultParameters: { temperature: 0.7, top_p: 0.95, top_k: null }
    reasoning:
      mandatory: false
      defaultEnabled: true
      supportedEfforts: [none, low, medium, high]
      defaultEffort: medium
    displayPricing:
      inputNanoPerMillion: 390000000
      cachedInputNanoPerMillion: 11700000
      outputNanoPerMillion: 1170000000
      requestNanoUsd: 1000000
      imageNanoUsd: 2500000
      webSearchNanoUsd: 14000000
      internalReasoningNanoPerMillion: 1170000000
      inputCacheWriteNanoPerMillion: 487500000
"#;

const MINIMAL: &str = r"
  - id: minimal-1
    provider: p
    providerModel: minimal-1
    contextLength: 8192
    maxCompletionTokens: 1024
    displayPricing: { inputNanoPerMillion: 130000000, outputNanoPerMillion: 1300000000 }
";

fn golden(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    serde_json::from_str(&std::fs::read_to_string(path.join(name)).unwrap()).unwrap()
}

#[test]
fn a_rich_entry_lists_every_openrouter_field() {
    assert_eq!(only(RICH).to_json(), golden("model-rich.json"));
}

#[test]
fn a_minimal_entry_lists_openrouters_nulls_and_defaults() {
    // Nothing optional is set: the keys are still there, null or empty as OpenRouter lists an unknown.
    assert_eq!(only(MINIMAL).to_json(), golden("model-minimal.json"));
}

#[test]
fn the_modality_is_derived_from_the_lists() {
    let text = MINIMAL.replace(
        "contextLength: 8192",
        "inputModalities: [text, image, video]\n    contextLength: 8192",
    );
    assert_eq!(
        only(&text).to_json()["architecture"]["modality"],
        "text+image+video->text"
    );
}

#[test]
fn prices_are_exact_decimal_strings() {
    let pricing = only(RICH).to_json()["pricing"].clone();
    assert_eq!(
        pricing,
        json!({
            "prompt": "0.0000003900",
            "completion": "0.0000011700",
            "input_cache_read": "0.0000000117",
            "input_cache_write": "0.0000004875",
            "internal_reasoning": "0.0000011700",
            "request": "0.0010000000",
            "image": "0.0025000000",
            "web_search": "0.0140000000",
        })
    );
}

#[test]
fn the_reasoning_rules_refuse_what_the_responses_api_would_not_take() {
    let with = |reasoning: &str| {
        errors_of(&format!(
            "  - id: m\n    provider: p\n    providerModel: m\n    contextLength: 1\n    maxCompletionTokens: 1\n    supportedParameters: [reasoning]\n    displayPricing: {{ inputNanoPerMillion: 1, outputNanoPerMillion: 1 }}\n    reasoning: {reasoning}\n"
        ))
    };
    let unknown = with("{ supportedEfforts: [low, extreme] }");
    assert!(
        unknown.contains("models[0].reasoning.supportedEfforts"),
        "{unknown}"
    );
    assert!(unknown.contains("reasoning.effort"), "{unknown}");
    let twice = with("{ supportedEfforts: [low, low] }");
    assert!(twice.contains("twice"), "{twice}");
    let default = with("{ supportedEfforts: [low, high], defaultEffort: medium }");
    assert!(
        default.contains("models[0].reasoning.defaultEffort"),
        "{default}"
    );
    let none_default = with("{ defaultEffort: low }");
    assert!(none_default.contains("defaultEffort"), "{none_default}");
    let mandatory = with("{ mandatory: true, supportedEfforts: [none, low] }");
    assert!(
        mandatory.contains("models[0].reasoning.mandatory"),
        "{mandatory}"
    );
    // A key the file does not know is refused too (deny_unknown_fields).
    let unknown_key = with("{ levels: [low] }");
    assert!(unknown_key.contains("models.0.reasoning"), "{unknown_key}");
}

#[test]
fn a_reasoning_model_must_list_the_reasoning_parameter() {
    let errors = errors_of(
        "  - id: m\n    provider: p\n    providerModel: m\n    contextLength: 1\n    maxCompletionTokens: 1\n    supportedParameters: [tools]\n    displayPricing: { inputNanoPerMillion: 1, outputNanoPerMillion: 1 }\n    reasoning: { supportedEfforts: [low] }\n",
    );
    assert!(errors.contains("models[0].supportedParameters"), "{errors}");
}

#[test]
fn the_other_new_fields_are_checked() {
    let base = |extra: &str| {
        errors_of(&format!(
            "  - id: m\n    provider: p\n    providerModel: m\n    contextLength: 1\n    maxCompletionTokens: 1\n    displayPricing: {{ inputNanoPerMillion: 1, outputNanoPerMillion: 1{} }}\n{}",
            if extra.starts_with("requestNanoUsd") {
                format!(", {extra}")
            } else {
                String::new()
            },
            if extra.starts_with("requestNanoUsd") {
                String::new()
            } else {
                format!("    {extra}\n")
            },
        ))
    };
    assert!(
        base("defaultParameters: { temprature: 1 }")
            .contains("models[0].defaultParameters.temprature")
    );
    assert!(
        base("perRequestLimits: { promptTokens: 0, completionTokens: 5 }")
            .contains("perRequestLimits")
    );
    assert!(base("canonicalSlug: \"\"").contains("canonicalSlug"));
    assert!(base("requestNanoUsd: 999999999999999").contains("requestNanoUsd"));
    assert!(base("isModerated: maybe").contains("isModerated"));
    assert!(base("knowledgeCutoff: yesterday").contains("knowledgeCutoff"));
    assert!(base("expirationDate: 2027-02-30").contains("expirationDate"));
}

fn reasoning_entry() -> ModelEntry {
    let mut with_levels = entry("m-levels", "levels-model", &["text"]);
    with_levels.extras.reasoning = Some(adam_gateway::catalogue::Reasoning {
        mandatory: false,
        default_enabled: Some(true),
        supported_efforts: vec!["low".to_owned(), "high".to_owned()],
        default_effort: Some("high".to_owned()),
    });
    with_levels
}

#[tokio::test]
async fn an_effort_the_model_does_not_list_is_a_400_before_the_provider_is_called() {
    let harness = start(Options {
        models: Some(vec![
            reasoning_entry(),
            entry("m-json", "json-model", &["text"]),
        ]),
        ..Options::default()
    })
    .await;
    let refused = harness
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-levels", "input": "hi", "reasoning": {"effort": "medium"}}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 400);
    let body: Value = refused.json().await.unwrap();
    assert_eq!(body["error"]["code"], "reasoning_effort_not_supported");
    assert_eq!(body["error"]["param"], "reasoning.effort");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("low, high")
    );
    assert!(
        harness.stub.seen.lock().await.is_empty(),
        "nothing went upstream"
    );

    // A listed effort, no effort, and a model that lists none all pass through.
    for body in [
        json!({"model": "m-levels", "input": "hi", "reasoning": {"effort": "low"}}),
        json!({"model": "m-levels", "input": "hi"}),
        json!({"model": "m-json", "input": "hi", "reasoning": {"effort": "xhigh"}}),
    ] {
        let ok = harness
            .post("/openai/v1/responses", &body)
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), 200, "{body}");
    }
}

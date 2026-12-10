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
        budgets: Vec::new(),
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

// --- Effort budgets (draft ADR `docs/adr/proposed-effort-budgets.md`) ---------------------------------------------------

/// One model with the given `reasoning` object, 8192 output tokens at most, on the file's Responses provider.
fn budget_model(reasoning: &str) -> String {
    format!(
        "  - id: m\n    provider: p\n    providerModel: m\n    contextLength: 100000\n    maxCompletionTokens: 8192\n    supportedParameters: [reasoning]\n    displayPricing: {{ inputNanoPerMillion: 1, outputNanoPerMillion: 1 }}\n    reasoning: {reasoning}\n"
    )
}

/// Fails first: before the change `budgets` is an unknown key, so the load is refused and `only` panics.
#[test]
fn a_table_of_budgets_derives_the_listed_efforts_lowest_first() {
    // The table is written out of order; the listing is not.
    let optional = only(&budget_model(
        "{ budgets: { max: null, high: 8191, low: 512, medium: 2048 }, defaultEffort: medium, defaultEnabled: true }",
    ));
    assert_eq!(
        optional.to_json()["reasoning"],
        json!({
            "mandatory": false,
            "default_enabled": true,
            "supported_efforts": ["none", "low", "medium", "high", "max"],
            "default_effort": "medium",
        })
    );
    // The numbers are not part of the listing.
    assert!(!optional.to_json().to_string().contains("512"));
    // A model that always reasons has no `none`.
    let mandatory = only(&budget_model(
        "{ mandatory: true, budgets: { low: 512, max: null } }",
    ));
    assert_eq!(
        mandatory.to_json()["reasoning"],
        json!({"mandatory": true, "supported_efforts": ["low", "max"]})
    );
    // Written out too, in any order, the list may agree with the table.
    only(&budget_model(
        "{ supportedEfforts: [high, none, low], budgets: { low: 1, high: 2 } }",
    ));
}

/// Fails first: before the change every one of these is refused for the unknown key `budgets`, but none of the messages
/// below exists, so each `contains` assertion fails.
#[test]
fn a_table_of_budgets_is_checked_at_load() {
    let with = |reasoning: &str| errors_of(&budget_model(reasoning));
    let unknown = with("{ budgets: { extreme: 10 } }");
    assert!(
        unknown.contains("models[0].reasoning.budgets.extreme"),
        "{unknown}"
    );
    let none = with("{ budgets: { none: 10 } }");
    assert!(none.contains("models[0].reasoning.budgets.none"), "{none}");
    assert!(none.contains("no budget"), "{none}");
    // `null` is a level with no limit; for `none` it still says nothing that makes sense.
    assert!(with("{ budgets: { none: null } }").contains("budgets.none"));
    let zero = with("{ budgets: { low: 0 } }");
    assert!(zero.contains("budgets.low"), "{zero}");
    assert!(zero.contains("at least 1"), "{zero}");
    // maxCompletionTokens is 8192: the budget must be strictly below it.
    let over = with("{ budgets: { high: 8192 } }");
    assert!(
        over.contains("below the model's maxCompletionTokens"),
        "{over}"
    );
    let disagree = with("{ supportedEfforts: [none, low], budgets: { low: 10, high: 20 } }");
    assert!(
        disagree.contains("supportedEfforts must list the efforts"),
        "{disagree}"
    );
    // `none` is derived for an optional model, so a list without it disagrees too.
    let no_none = with("{ supportedEfforts: [low], budgets: { low: 10 } }");
    assert!(
        no_none.contains("supportedEfforts must list the efforts"),
        "{no_none}"
    );
    let default = with("{ budgets: { low: 10 }, defaultEffort: high }");
    assert!(
        default.contains("models[0].reasoning.defaultEffort"),
        "{default}"
    );
    assert!(default.contains("key of budgets"), "{default}");
    // A negative number is no `u64`.
    assert!(!with("{ budgets: { low: -1 } }").is_empty());
}

/// Fails first: the first load fails on the unknown key `budgets`, so the `expect` of the Responses provider panics.
#[test]
fn a_table_of_budgets_needs_a_provider_that_passes_the_body_on() {
    let model = budget_model("{ budgets: { low: 10 } }");
    load(&model).expect("a Responses provider takes the table");
    let translated = file(&model).replace(
        "wires: [responses]",
        "wires: [responses]\n    upstreamWire: chat_completions",
    );
    let errors = load_str::<FileConfig>("test.yaml", &translated, &ProcessResolver)
        .and_then(|loaded| Config::from_file(&loaded))
        .expect_err("refused")
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(errors.contains("models[0].reasoning.budgets"), "{errors}");
    assert!(errors.contains("upstreamWire: responses"), "{errors}");
}

/// Guards that a model with no table is untouched. Passes before the change and must keep passing.
#[test]
fn a_model_with_no_table_lists_exactly_what_it_listed() {
    assert_eq!(
        reasoning_entry().to_json()["reasoning"],
        json!({
            "mandatory": false,
            "default_enabled": true,
            "supported_efforts": ["low", "high"],
            "default_effort": "high",
        })
    );
    let loaded = only(&budget_model("{ supportedEfforts: [none, low] }"));
    assert_eq!(
        loaded.to_json()["reasoning"],
        json!({"mandatory": false, "supported_efforts": ["none", "low"]})
    );
    assert!(loaded.extras.reasoning.unwrap().budgets.is_empty());
}

/// A model that takes a budget: `none`, `low`, `high` and `max`; the table is `low` 512, `high` 8192 (below the entry's
/// 16384) and `max` with no limit.
fn budget_entry() -> ModelEntry {
    let mut model = entry("m-budget", "budget-model", &["text"]);
    model.extras.reasoning = Some(adam_gateway::catalogue::Reasoning {
        mandatory: false,
        default_enabled: None,
        supported_efforts: vec![
            "none".to_owned(),
            "low".to_owned(),
            "high".to_owned(),
            "max".to_owned(),
        ],
        default_effort: None,
        budgets: vec![
            ("low".to_owned(), Some(512)),
            ("high".to_owned(), Some(8192)),
            ("max".to_owned(), None),
        ],
    });
    model
}

async fn budget_harness() -> common::Harness {
    start(Options {
        models: Some(vec![
            budget_entry(),
            reasoning_entry(),
            entry("m-json", "json-model", &["text"]),
        ]),
        ..Options::default()
    })
    .await
}

/// The body the upstream got for `body`, after asserting the call succeeded.
async fn upstream_body(harness: &common::Harness, body: Value) -> Value {
    let before = harness.stub.seen.lock().await.len();
    let response = harness
        .post("/openai/v1/responses", &body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{body}");
    let seen = harness.stub.seen.lock().await;
    assert_eq!(seen.len(), before + 1);
    seen[before].body.clone()
}

/// Fails first: the upstream body has no `thinking_budget_tokens`, and still has `reasoning.effort` (and until the
/// `budgets` field exists the file does not compile). The level word never goes upstream: the template can refuse it.
#[tokio::test]
async fn an_effort_with_a_budget_goes_upstream_with_that_budget() {
    let harness = budget_harness().await;
    let sent = upstream_body(
        &harness,
        json!({"model": "m-budget", "input": "hi", "reasoning": {"effort": "low"}}),
    )
    .await;
    assert!(sent.get("reasoning").is_none(), "{sent}");
    assert_eq!(sent["thinking_budget_tokens"], 512);
    assert_eq!(sent["model"], "budget-model");
    let high = upstream_body(
        &harness,
        json!({"model": "m-budget", "input": "hi", "reasoning": {"effort": "high"}}),
    )
    .await;
    assert_eq!(high["thinking_budget_tokens"], 8192);
    // What else the caller put in `reasoning` stays; only the level goes.
    let kept = upstream_body(
        &harness,
        json!({"model": "m-budget", "input": "hi", "reasoning": {"effort": "low", "summary": "auto"}}),
    )
    .await;
    assert_eq!(kept["reasoning"], json!({"summary": "auto"}));
    assert_eq!(kept["thinking_budget_tokens"], 512);
}

/// A level the table gives `null` is listed, but the level word and any budget stay out of the body: thinking on, no limit.
/// Fails first: the body keeps `reasoning.effort: max`.
#[tokio::test]
async fn a_level_with_no_limit_sends_neither_the_level_nor_a_budget() {
    let harness = budget_harness().await;
    let sent = upstream_body(
        &harness,
        json!({"model": "m-budget", "input": "hi", "max_output_tokens": 100, "reasoning": {"effort": "max"}}),
    )
    .await;
    assert!(sent.get("reasoning").is_none(), "{sent}");
    assert!(sent.get("thinking_budget_tokens").is_none(), "{sent}");
    assert!(sent.get("reasoning_budget_tokens").is_none(), "{sent}");
    assert_eq!(sent["model"], "budget-model");
}

/// `none` turns thinking off upstream and carries no budget; a call with no effort carries none either. Passes before the
/// change (it guards the rule), and is the half of the feature that must not move.
#[tokio::test]
async fn none_and_no_effort_carry_no_budget() {
    let harness = budget_harness().await;
    let off = upstream_body(
        &harness,
        json!({"model": "m-budget", "input": "hi", "reasoning": {"effort": "none"}}),
    )
    .await;
    assert_eq!(off["reasoning"]["effort"], "none");
    assert!(off.get("thinking_budget_tokens").is_none(), "{off}");
    let silent = upstream_body(&harness, json!({"model": "m-budget", "input": "hi"})).await;
    assert!(silent.get("thinking_budget_tokens").is_none(), "{silent}");
}

/// An effort the entry does not list is refused as before, with the derived list in the message. Fails first only on the
/// message: the derived list `none, low, high` does not exist before the change.
#[tokio::test]
async fn an_effort_the_table_does_not_give_is_refused_as_before() {
    let harness = budget_harness().await;
    let refused = harness
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-budget", "input": "hi", "reasoning": {"effort": "medium"}}),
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
            .contains("none, low, high, max")
    );
    assert!(harness.stub.seen.lock().await.is_empty());
}

/// Fails first: a client-sent budget is passed on today, so the status is 200, not 400.
#[tokio::test]
async fn a_client_sent_budget_is_refused_for_a_model_with_a_table_and_passed_for_the_others() {
    let harness = budget_harness().await;
    for member in ["thinking_budget_tokens", "reasoning_budget_tokens"] {
        let mut body = json!({"model": "m-budget", "input": "hi", "reasoning": {"effort": "low"}});
        body[member] = json!(7);
        let refused = harness
            .post("/openai/v1/responses", &body)
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), 400, "{member}");
        let error: Value = refused.json().await.unwrap();
        assert_eq!(error["error"]["code"], "unknown_parameter");
        assert_eq!(error["error"]["param"], member);
    }
    assert!(harness.stub.seen.lock().await.is_empty());
    // A model with no table: today's behaviour, the member is passed on as an unknown one.
    let passed = upstream_body(
        &harness,
        json!({"model": "m-json", "input": "hi", "thinking_budget_tokens": 7}),
    )
    .await;
    assert_eq!(passed["thinking_budget_tokens"], 7);
}

/// A model with no table gets the body it got before: the effort passes, nothing is added. Guards; passes before.
#[tokio::test]
async fn a_model_with_no_table_is_sent_the_body_it_was_sent_before() {
    let harness = budget_harness().await;
    let sent = upstream_body(
        &harness,
        json!({"model": "m-levels", "input": "hi", "reasoning": {"effort": "low"}}),
    )
    .await;
    assert_eq!(sent["reasoning"], json!({"effort": "low"}));
    assert!(sent.get("thinking_budget_tokens").is_none(), "{sent}");
    assert!(sent.get("reasoning_budget_tokens").is_none(), "{sent}");
}

/// The budget never exceeds a lower `max_output_tokens` of the caller, and is the table's value under a higher one.
/// Fails first on the missing member.
#[tokio::test]
async fn the_budget_is_capped_at_the_callers_output_limit() {
    let harness = budget_harness().await;
    let capped = upstream_body(
        &harness,
        json!({"model": "m-budget", "input": "hi", "max_output_tokens": 500, "reasoning": {"effort": "high"}}),
    )
    .await;
    assert_eq!(capped["thinking_budget_tokens"], 500);
    assert_eq!(capped["max_output_tokens"], 500);
    let roomy = upstream_body(
        &harness,
        json!({"model": "m-budget", "input": "hi", "max_output_tokens": 20000, "reasoning": {"effort": "high"}}),
    )
    .await;
    assert_eq!(roomy["thinking_budget_tokens"], 8192);
}

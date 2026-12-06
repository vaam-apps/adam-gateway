//! The adapter matrix (ADR-AG-0001, decision 11): `docs/adapter-matrix.md` is generated from `src/matrix.rs`, and each
//! adapter does what the matrix says it refuses.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use adam_gateway::anthropic::{AnthropicSettings, to_messages_request};
use adam_gateway::chat::{ChatAdapter, ChatFlavour, to_chat_request};
use adam_gateway::gemini::{GeminiSettings, to_gemini_request};
use adam_gateway::matrix::{self, Endpoint, Field, Handling, UNSUPPORTED};
use adam_gateway::provider::{ResponsesEndpoint, UpstreamWire};
use adam_gateway::provider_bedrock::{AnthropicBedrock, BedrockSettings, to_invoke_body};
use adam_gateway::provider_chat::ChatUpstream;
use adam_gateway::provider_deepinfra::DeepInfra;
use adam_gateway::provider_fireworks::Fireworks;
use adam_gateway::provider_mistral::Mistral;
use adam_gateway::provider_openrouter::OpenRouter;
use adam_gateway::provider_together::Together;
use common::{Options, entry, start};
use serde_json::{Map, Value, json};

const PAGE: &str = "../../docs/adapter-matrix.md";
const BEGIN: &str = "<!-- matrix:begin -->";
const END: &str = "<!-- matrix:end -->";

/// The page with the generated tables between the two markers.
fn expected(page: &str) -> String {
    let begin = page.find(BEGIN).expect("the begin marker") + BEGIN.len();
    let end = page.find(END).expect("the end marker");
    format!(
        "{}\n\n{}\n{}",
        &page[..begin],
        matrix::render().trim_end(),
        &page[end..]
    )
}

#[test]
fn the_committed_table_is_the_one_the_code_generates() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(PAGE);
    let page = std::fs::read_to_string(&path).expect("docs/adapter-matrix.md");
    let wanted = expected(&page);
    if std::env::var("UPDATE_ADAPTER_MATRIX").is_ok() {
        std::fs::write(&path, &wanted).unwrap();
        return;
    }
    assert!(
        page == wanted,
        "docs/adapter-matrix.md is not what crates/adam-gateway/src/matrix.rs generates. \
         Write it again with: UPDATE_ADAPTER_MATRIX=1 cargo test -p adam-gateway --test adapter_matrix"
    );
}

#[test]
fn every_endpoint_and_field_has_a_cell_for_every_wire() {
    for wire in matrix::WIRES {
        for endpoint in Endpoint::ALL {
            let cell = matrix::endpoint(wire, endpoint);
            // Only a Responses upstream can pass an endpoint it lists.
            assert!(cell.pass_with.is_none() || wire == UpstreamWire::Responses);
        }
        for field in Field::ALL {
            let _ = matrix::field(wire, field);
        }
    }
    let rendered = matrix::render();
    for endpoint in Endpoint::ALL {
        assert!(rendered.contains(endpoint.name()));
    }
    for field in Field::ALL {
        assert!(rendered.contains(field.name()));
    }
}

#[test]
fn a_listed_endpoint_is_passed_and_an_unlisted_one_is_emulated() {
    let responses = UpstreamWire::Responses;
    let none = matrix::effective(responses, &[], Endpoint::Compact);
    assert_eq!(none.handling, Handling::Emulate);
    let listed = matrix::effective(responses, &[ResponsesEndpoint::Compact], Endpoint::Compact);
    assert_eq!(listed.handling, Handling::Pass);
    // Listing one endpoint changes that endpoint only.
    assert_eq!(
        matrix::effective(
            responses,
            &[ResponsesEndpoint::Compact],
            Endpoint::InputTokens
        )
        .handling,
        Handling::Emulate
    );
    // Another wire ignores `supports`.
    assert_eq!(
        matrix::effective(
            UpstreamWire::ChatCompletions,
            &[ResponsesEndpoint::Compact],
            Endpoint::Compact
        )
        .handling,
        Handling::Emulate
    );
}

/// A create body with `extra` set.
fn body(extra: Value) -> Map<String, Value> {
    let mut body = json!({"model": "m", "input": "hi"});
    body.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    body.as_object().unwrap().clone()
}

/// What the adapter of `wire` makes of a create body: whether it carries it.
fn carries(wire: UpstreamWire, body: &Map<String, Value>) -> bool {
    match wire {
        UpstreamWire::ChatCompletions => to_chat_request(body, ChatFlavour::default()).is_ok(),
        UpstreamWire::DeepInfra => DeepInfra.request(body).is_ok(),
        UpstreamWire::OpenRouter => OpenRouter.request(body).is_ok(),
        UpstreamWire::Fireworks => Fireworks.request(body).is_ok(),
        UpstreamWire::Together => Together.request(body).is_ok(),
        UpstreamWire::Mistral => Mistral.request(body).is_ok(),
        // Vertex AI carries the same Messages body: the same translation decides.
        UpstreamWire::AnthropicMessages | UpstreamWire::AnthropicVertex => {
            to_messages_request(body, &AnthropicSettings::default()).is_ok()
        }
        UpstreamWire::GeminiGenerateContent => {
            to_gemini_request(body, GeminiSettings::default()).is_ok()
        }
        UpstreamWire::AnthropicBedrock => to_invoke_body(body, &BedrockSettings::default()).is_ok(),
        UpstreamWire::Responses => true,
        // A speech provider carries no Responses body: it is not a column of the matrix.
        UpstreamWire::OpenaiTranscriptions
        | UpstreamWire::WhisperCpp
        | UpstreamWire::OpenaiSpeech => false,
    }
}

#[test]
fn each_adapter_refuses_what_the_matrix_says_it_refuses() {
    let samples = [
        (Field::Conversation, json!({"conversation": "conv_1"})),
        (
            Field::HostedTools,
            json!({"tools": [{"type": "web_search"}]}),
        ),
        (
            Field::StructuredOutput,
            json!({"text": {"format": {"type": "json_schema", "name": "x", "schema": {"type": "object"}}}}),
        ),
        (
            Field::FunctionTools,
            json!({"tools": [{"type": "function", "name": "f", "parameters": {"type": "object"}}]}),
        ),
        (
            Field::ReasoningEffort,
            json!({"reasoning": {"effort": "low"}}),
        ),
        (
            Field::PreviousResponseId,
            json!({"previous_response_id": "resp_1"}),
        ),
        (Field::Background, json!({"background": true})),
    ];
    for wire in matrix::WIRES {
        for (field, extra) in &samples {
            let cell = matrix::field(wire, *field);
            let carried = carries(wire, &body(extra.clone()));
            match cell.handling {
                // A refused field is refused by the adapter, with the code `unsupported_for_model` (checked below by HTTP).
                Handling::Refuse(code) => {
                    assert_eq!(code, UNSUPPORTED);
                    assert!(
                        !carried,
                        "{wire:?} carries {field:?}, the matrix refuses it"
                    );
                }
                // A passed field is carried by the adapter.
                Handling::Pass => {
                    assert!(carried, "{wire:?} refuses {field:?}, the matrix passes it")
                }
                // An emulated field reaches the adapter only after the gateway took it out of the body (the history,
                // the background task): the adapter itself still refuses the raw field.
                Handling::Emulate => {
                    if wire != UpstreamWire::Responses {
                        assert!(
                            !carried,
                            "{wire:?} carries the raw {field:?}: the gateway would not need to emulate it"
                        );
                    }
                }
            }
        }
    }
}

/// A named Chat Completions provider whose address nothing listens on: each refusal comes before a call.
fn named<A: ChatAdapter>(adapter: A) -> Options {
    Options {
        provider: Some(std::sync::Arc::new(
            ChatUpstream::with_adapter(
                "stub".to_owned(),
                "http://127.0.0.1:9",
                vec![adam_gateway::wire::Wire::Responses],
                Some("key".to_owned()),
                "openai".to_owned(),
                std::time::Duration::from_secs(10),
                adapter,
            )
            .unwrap(),
        )),
        ..Options::default()
    }
}

#[tokio::test]
async fn the_refusal_codes_are_the_ones_the_matrix_names() {
    for (upstream, wire) in [
        (named(DeepInfra), UpstreamWire::DeepInfra),
        (named(OpenRouter), UpstreamWire::OpenRouter),
        (named(Fireworks), UpstreamWire::Fireworks),
        (named(Together), UpstreamWire::Together),
        (named(Mistral), UpstreamWire::Mistral),
        (
            Options {
                chat: Some(ChatFlavour::default()),
                ..Options::default()
            },
            UpstreamWire::ChatCompletions,
        ),
        (
            Options {
                anthropic: Some(AnthropicSettings::default()),
                ..Options::default()
            },
            UpstreamWire::AnthropicMessages,
        ),
        (
            Options {
                gemini: Some(GeminiSettings::default()),
                ..Options::default()
            },
            UpstreamWire::GeminiGenerateContent,
        ),
        (
            Options {
                // Each refusal comes before a call, so the provider's address is never reached.
                provider: Some(std::sync::Arc::new(
                    AnthropicBedrock::new(
                        "stub".to_owned(),
                        "http://127.0.0.1:9",
                        vec![adam_gateway::wire::Wire::Responses],
                        Some("key".to_owned()),
                        "aws.bedrock".to_owned(),
                        std::time::Duration::from_secs(10),
                        BedrockSettings::default(),
                    )
                    .unwrap(),
                )),
                ..Options::default()
            },
            UpstreamWire::AnthropicBedrock,
        ),
        (
            Options {
                // As for Bedrock: each refusal comes before the token is asked for, so nothing listens there.
                provider: Some(common::vertex_provider(
                    "127.0.0.1:9".parse().unwrap(),
                    "global",
                    AnthropicSettings::default(),
                )),
                ..Options::default()
            },
            UpstreamWire::AnthropicVertex,
        ),
    ] {
        let harness = start(Options {
            models: Some(vec![entry("m-json", "json-model", &["text"])]),
            ..upstream
        })
        .await;
        for (field, extra, code) in [
            (
                Field::Conversation,
                json!({"conversation": "conv_1"}),
                UNSUPPORTED,
            ),
            (
                Field::HostedTools,
                json!({"tools": [{"type": "web_search"}]}),
                UNSUPPORTED,
            ),
            (
                Field::ForeignCompaction,
                json!({"input": [{"type": "compaction", "id": "cmp_1", "encrypted_content": "blob"}]}),
                "compaction_item_unsupported",
            ),
        ] {
            assert_eq!(
                matrix::field(wire, field).handling,
                Handling::Refuse(code),
                "{wire:?} {field:?}"
            );
            let mut request = json!({"model": "m-json", "input": "hi"});
            request
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let response = harness
                .post("/openai/v1/responses", &request)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 400, "{wire:?} {field:?}");
            let answer: Value = response.json().await.unwrap();
            assert_eq!(answer["error"]["code"], code, "{wire:?} {field:?}");
        }
    }
}

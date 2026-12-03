//! The wire format the gateway names (ADR-0058). A closed enum, so a new wire fails to compile everywhere a
//! provider or a route is matched. The first version has one: OpenAI's Responses API, the default wire
//! everywhere (the owner, 2026-11-30). Another wire is a new variant and a new adapter, never a quiet fallback.

use schemars::JsonSchema;
use serde::Deserialize;

/// A wire format a caller speaks to the gateway and a provider speaks upstream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Wire {
    /// OpenAI's Responses API, `POST /v1/responses`.
    Responses,
}

impl Wire {
    /// The path below a provider's base URL for this wire.
    #[must_use]
    pub fn upstream_path(self) -> &'static str {
        match self {
            Self::Responses => "/responses",
        }
    }

    /// `gen_ai.operation.name`: `responses`, a well-known value of the OpenAI conventions
    /// (semantic-conventions-genai v0.1.0).
    #[must_use]
    pub fn genai_operation(self) -> &'static str {
        match self {
            Self::Responses => "responses",
        }
    }

    /// `openai.api.type`.
    #[must_use]
    pub fn openai_api_type(self) -> &'static str {
        match self {
            Self::Responses => "responses",
        }
    }

    /// The `operation` of the usage event.
    #[must_use]
    pub fn operation(self) -> &'static str {
        match self {
            Self::Responses => "responses",
        }
    }
}

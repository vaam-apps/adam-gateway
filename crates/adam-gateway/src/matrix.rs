//! The adapter matrix (ADR-AG-0001, decision 11): what each upstream wire does with each endpoint of the Responses API and
//! with each create field the adapters treat specially. A cell is one of three things:
//!
//! - **pass**: the upstream does the work. The call goes to it as it is, or translated to its own wire (a Chat
//!   Completions upstream answers a create, an Anthropic one counts tokens with `count_tokens`).
//! - **emulate**: the gateway does the work itself, from its response store or with its own code.
//! - **refuse**: the gateway answers `400` with a stable `error.code`.
//!
//! The table in `docs/adapter-matrix.md` is generated from this module ([`render`]), and `tests/adapter_matrix.rs` fails when
//! the committed page differs. Another test makes each adapter prove the refusals declared here. A provider narrows or widens
//! a cell in the file with `providers[].supports` ([`effective`]).

use crate::provider::{ResponsesEndpoint, UpstreamWire};

/// What a wire does with one thing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handling {
    /// The upstream does the work.
    Pass,
    /// The gateway does the work.
    Emulate,
    /// The gateway answers `400` with this `error.code`.
    Refuse(&'static str),
}

impl Handling {
    fn word(self) -> String {
        match self {
            Self::Pass => "pass".to_owned(),
            Self::Emulate => "emulate".to_owned(),
            Self::Refuse(code) => format!("refuse `{code}`"),
        }
    }
}

/// One cell: the handling, a short note on how or when, and the `providers[].supports` entry that turns it into a pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    /// What the wire does by default.
    pub handling: Handling,
    /// How, or under which condition, in a few words. May be empty.
    pub note: &'static str,
    /// The `providers[].supports` entry that makes a Responses provider pass this instead of emulating it.
    pub pass_with: Option<ResponsesEndpoint>,
}

const fn cell(handling: Handling, note: &'static str) -> Cell {
    Cell {
        handling,
        note,
        pass_with: None,
    }
}

/// An endpoint of the Responses API, as the gateway serves it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Endpoint {
    /// `POST /responses`.
    Create,
    /// `GET /responses/{id}`.
    Retrieve,
    /// `DELETE /responses/{id}`.
    Delete,
    /// `GET /responses/{id}/input_items`.
    InputItems,
    /// `GET /responses/{id}/context`: the context breakdown of a stored conversation (ADR-AG-0007).
    Context,
    /// `POST /responses/{id}/cancel`.
    Cancel,
    /// `POST /responses/input_tokens`.
    InputTokens,
    /// `POST /responses/compact`.
    Compact,
    /// `GET /responses` with a WebSocket upgrade.
    Websocket,
    /// `POST /chat/completions`, a **legacy** front door (the owner's decision of 2026-12-04): its successor is
    /// `POST /responses`.
    ChatCompletions,
}

impl Endpoint {
    /// Every endpoint, in the order of the table.
    pub const ALL: [Self; 10] = [
        Self::Create,
        Self::Retrieve,
        Self::Delete,
        Self::InputItems,
        Self::Context,
        Self::Cancel,
        Self::InputTokens,
        Self::Compact,
        Self::Websocket,
        Self::ChatCompletions,
    ];

    /// The name in the table.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Create => "`POST /responses`",
            Self::Retrieve => "`GET /responses/{id}`",
            Self::Delete => "`DELETE /responses/{id}`",
            Self::InputItems => "`GET /responses/{id}/input_items`",
            Self::Context => "`GET /responses/{id}/context`",
            Self::Cancel => "`POST /responses/{id}/cancel`",
            Self::InputTokens => "`POST /responses/input_tokens`",
            Self::Compact => "`POST /responses/compact`",
            Self::Websocket => "`GET /responses` (WebSocket)",
            Self::ChatCompletions => "`POST /chat/completions` (legacy)",
        }
    }
}

/// A create field (or a part of one) the adapters treat specially.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    /// `previous_response_id`.
    PreviousResponseId,
    /// `conversation`.
    Conversation,
    /// `background`.
    Background,
    /// `store`.
    Store,
    /// `tools` that are functions.
    FunctionTools,
    /// `tools` that are hosted tools (web search, file search, code interpreter, MCP, computer use).
    HostedTools,
    /// `text.format` of `json_object` or `json_schema`.
    StructuredOutput,
    /// `reasoning.effort`.
    ReasoningEffort,
    /// A `compaction` item in `input` that the gateway did not make.
    ForeignCompaction,
}

impl Field {
    /// Every field, in the order of the table.
    pub const ALL: [Self; 9] = [
        Self::PreviousResponseId,
        Self::Conversation,
        Self::Background,
        Self::Store,
        Self::FunctionTools,
        Self::HostedTools,
        Self::StructuredOutput,
        Self::ReasoningEffort,
        Self::ForeignCompaction,
    ];

    /// The name in the table.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::PreviousResponseId => "`previous_response_id`",
            Self::Conversation => "`conversation`",
            Self::Background => "`background`",
            Self::Store => "`store`",
            Self::FunctionTools => "`tools` (function)",
            Self::HostedTools => "`tools` (hosted)",
            Self::StructuredOutput => "`text.format` (JSON)",
            Self::ReasoningEffort => "`reasoning.effort`",
            Self::ForeignCompaction => "`compaction` item in `input`",
        }
    }
}

/// The wires of the table, in its column order.
pub const WIRES: [UpstreamWire; 11] = [
    UpstreamWire::Responses,
    UpstreamWire::ChatCompletions,
    UpstreamWire::DeepInfra,
    UpstreamWire::OpenRouter,
    UpstreamWire::Fireworks,
    UpstreamWire::Together,
    UpstreamWire::Mistral,
    UpstreamWire::AnthropicMessages,
    UpstreamWire::GeminiGenerateContent,
    UpstreamWire::AnthropicBedrock,
    UpstreamWire::AnthropicVertex,
];

/// The name of a wire in the table.
#[must_use]
pub fn wire_name(wire: UpstreamWire) -> &'static str {
    match wire {
        UpstreamWire::Responses => "Responses",
        UpstreamWire::ChatCompletions => "Chat Completions (self-hosted)",
        UpstreamWire::DeepInfra => "DeepInfra",
        UpstreamWire::OpenRouter => "OpenRouter",
        UpstreamWire::Fireworks => "Fireworks AI",
        UpstreamWire::Together => "Together AI",
        UpstreamWire::Mistral => "Mistral AI",
        UpstreamWire::AnthropicMessages => "Anthropic Messages",
        UpstreamWire::GeminiGenerateContent => "Gemini",
        UpstreamWire::AnthropicBedrock => "Anthropic on Bedrock",
        UpstreamWire::AnthropicVertex => "Anthropic on Vertex AI",
        // Not in the table (it has no Responses column): a speech provider serves `POST {openai}/audio/transcriptions` only.
        UpstreamWire::OpenaiTranscriptions => "Speech to text (OpenAI file API)",
        UpstreamWire::WhisperCpp => "Speech to text (whisper.cpp)",
        UpstreamWire::OpenaiSpeech => "Text to speech (OpenAI speech API)",
    }
}

/// Whether `wire` speaks Chat Completions: the `chat_completions` wire or a named provider's own (ADR-AG-0005).
#[must_use]
pub fn is_chat(wire: UpstreamWire) -> bool {
    matches!(
        wire,
        UpstreamWire::ChatCompletions
            | UpstreamWire::DeepInfra
            | UpstreamWire::OpenRouter
            | UpstreamWire::Fireworks
            | UpstreamWire::Together
            | UpstreamWire::Mistral
    )
}

/// The `error.code` of a request an adapter's wire cannot carry (`ProviderError::Unsupported`).
pub const UNSUPPORTED: &str = "unsupported_for_model";

/// What `wire` does with `endpoint`, with no `providers[].supports` entry.
#[must_use]
pub fn endpoint(wire: UpstreamWire, endpoint: Endpoint) -> Cell {
    use Handling::{Emulate, Pass};
    use UpstreamWire::{AnthropicMessages, GeminiGenerateContent, Responses};
    match (endpoint, wire) {
        (Endpoint::Create, Responses) => cell(Pass, "as it is"),
        (Endpoint::Create, _) => cell(Pass, "translated to the upstream's wire"),
        (Endpoint::Retrieve, _) => cell(Emulate, "from the response store"),
        (Endpoint::Delete, Responses) => cell(
            Emulate,
            "from the store, then a best-effort `DELETE` upstream",
        ),
        (Endpoint::Delete, _) => cell(Emulate, "from the response store"),
        (Endpoint::InputItems, _) => cell(Emulate, "from the response store"),
        (Endpoint::Context, _) => cell(
            Emulate,
            "from the response store and the catalogue; no provider call",
        ),
        (Endpoint::Cancel, _) => cell(Emulate, "the gateway runs and stops the task"),
        (Endpoint::InputTokens, Responses) => Cell {
            handling: Emulate,
            note: "the catalogue's tokenizer; refuse `input_tokens_unsupported` without one",
            pass_with: Some(ResponsesEndpoint::InputTokens),
        },
        (Endpoint::InputTokens, AnthropicMessages) => cell(Pass, "`count_tokens`"),
        (Endpoint::InputTokens, GeminiGenerateContent) => cell(Pass, "`countTokens`"),
        // A Chat Completions upstream, Bedrock and Vertex AI: none of them has a count the gateway calls.
        (Endpoint::InputTokens, _) => cell(
            Emulate,
            "the catalogue's tokenizer; refuse `input_tokens_unsupported` without one",
        ),
        (Endpoint::Compact, Responses) => Cell {
            handling: Emulate,
            note: "a summarising call to the same model",
            pass_with: Some(ResponsesEndpoint::Compact),
        },
        (Endpoint::Compact, _) => cell(Emulate, "a summarising call to the same model"),
        (Endpoint::ChatCompletions, _) => cell(
            Pass,
            "legacy, successor `POST /responses`: translated to a stateless create; refuse `unsupported_parameter` for what Chat cannot carry",
        ),
        (Endpoint::Websocket, _) => cell(
            Emulate,
            "the gateway serves the socket and runs each frame as a create",
        ),
    }
}

/// What `wire` does with `field`.
#[must_use]
pub fn field(wire: UpstreamWire, field: Field) -> Cell {
    use Handling::{Emulate, Pass, Refuse};
    use UpstreamWire::Responses;
    match (field, wire) {
        (Field::PreviousResponseId, Responses) => cell(
            Pass,
            "when the same provider kept the response; otherwise, or with `keepsResponses: false`, emulated from the store",
        ),
        (Field::PreviousResponseId, _) => cell(
            Emulate,
            "the stored history goes in `input`; refuse `unsupported_for_model` without a store",
        ),
        (Field::Conversation, Responses) => cell(Pass, "as it is"),
        (Field::Conversation, _) => cell(Refuse(UNSUPPORTED), ""),
        (Field::Background, _) => cell(
            Emulate,
            "the gateway runs the call; refuse `background_requires_store` without a store",
        ),
        (Field::Store, Responses) => cell(Pass, "as it is; the gateway keeps its own copy too"),
        (Field::Store, _) => cell(
            Emulate,
            "the gateway keeps the response; the upstream is not told",
        ),
        (Field::FunctionTools, Responses) => cell(Pass, "as it is"),
        (Field::FunctionTools, _) => cell(Pass, "translated"),
        (Field::HostedTools, Responses) => cell(Pass, "as it is"),
        (Field::HostedTools, _) => cell(Refuse(UNSUPPORTED), ""),
        (Field::StructuredOutput, Responses) => cell(Pass, "as it is"),
        (Field::StructuredOutput, chat) if is_chat(chat) => {
            cell(Pass, "translated to `response_format`")
        }
        (Field::StructuredOutput, _) => cell(Refuse(UNSUPPORTED), ""),
        (Field::ReasoningEffort, Responses) => cell(
            Pass,
            "refuse `reasoning_effort_not_supported` when the model lists other efforts",
        ),
        (Field::ReasoningEffort, _) => cell(
            Pass,
            "translated; refuse `reasoning_effort_not_supported` when the model lists other efforts",
        ),
        (Field::ForeignCompaction, Responses) => cell(Pass, "as it is"),
        (Field::ForeignCompaction, _) => cell(
            Refuse("compaction_item_unsupported"),
            "the gateway's own items are emulated",
        ),
    }
}

/// What a provider that speaks `wire` and lists `supports` in `providers[].supports` does with `endpoint`: a listed endpoint
/// is passed, any other is what [`endpoint`] says. Only a Responses upstream can list one.
#[must_use]
pub fn effective(wire: UpstreamWire, supports: &[ResponsesEndpoint], asked: Endpoint) -> Cell {
    let base = endpoint(wire, asked);
    match base.pass_with {
        Some(entry) if wire == UpstreamWire::Responses && supports.contains(&entry) => Cell {
            handling: Handling::Pass,
            note: "as it is, because the provider lists it in `supports`",
            pass_with: base.pass_with,
        },
        _ => base,
    }
}

fn text(cell: Cell) -> String {
    let mut out = cell.handling.word();
    if let Some(entry) = cell.pass_with {
        let name = match entry {
            ResponsesEndpoint::InputTokens => "input_tokens",
            ResponsesEndpoint::Compact => "compact",
        };
        out.push_str(&format!(" (pass with `supports: [{name}]`)"));
    }
    if !cell.note.is_empty() {
        out.push_str(&format!(": {}", cell.note));
    }
    out
}

fn table(title: &str, rows: &[(String, Vec<Cell>)]) -> String {
    let mut out = String::new();
    out.push_str(&format!("| {title} |"));
    for wire in WIRES {
        out.push_str(&format!(" {} |", wire_name(wire)));
    }
    out.push_str("\n|---|");
    for _ in WIRES {
        out.push_str("---|");
    }
    out.push('\n');
    for (name, cells) in rows {
        out.push_str(&format!("| {name} |"));
        for cell in cells {
            out.push_str(&format!(" {} |", text(*cell)));
        }
        out.push('\n');
    }
    out
}

/// The two tables of `docs/adapter-matrix.md`, as Markdown: the endpoints, then the create fields.
#[must_use]
pub fn render() -> String {
    let endpoints: Vec<(String, Vec<Cell>)> = Endpoint::ALL
        .iter()
        .map(|e| {
            (
                e.name().to_owned(),
                WIRES.iter().map(|w| endpoint(*w, *e)).collect(),
            )
        })
        .collect();
    let fields: Vec<(String, Vec<Cell>)> = Field::ALL
        .iter()
        .map(|f| {
            (
                f.name().to_owned(),
                WIRES.iter().map(|w| field(*w, *f)).collect(),
            )
        })
        .collect();
    format!(
        "{}\n{}",
        table("Endpoint", &endpoints),
        table("Create field", &fields)
    )
}
